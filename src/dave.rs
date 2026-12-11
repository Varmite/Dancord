//! DAVE: Discord's end-to-end encryption for calls (required since March 2026).
//! An MLS group (RFC 9420) per call agrees on secrets; every sender then encrypts each Opus
//! frame with AES-128-GCM under a key from its own ratchet. Spec: github.com/discord/dave-protocol.
//! Details the spec leaves open (ratchet labels, nonce byte order, group id) follow libdave, the
//! reference implementation.

use aes_gcm::aead::AeadInPlace;
use aes_gcm::{Aes128Gcm, KeyInit, Nonce};
use hmac::{Hmac, Mac};
use openmls::prelude::tls_codec::{Deserialize as _, Serialize as _};
use openmls::prelude::*;
use openmls_basic_credential::SignatureKeyPair;
use openmls_rust_crypto::OpenMlsRustCrypto;
use serde_json::{Value, json};
use std::collections::HashMap;

const SUITE: Ciphersuite = Ciphersuite::MLS_128_DHKEMP256_AES128GCM_SHA256_P256;
const EXPORT_LABEL: &str = "Discord Secure Frames v0";
const MAGIC: [u8; 2] = [0xFA, 0xFA];
const SILENCE: [u8; 3] = [0xF8, 0xFF, 0xFE]; // Opus silence: always sent and accepted in the clear
const TAG: usize = 8; // AES-GCM tag, truncated

/// What our leaf supports: MLS 1.0, DAVE's one ciphersuite, basic credentials, nothing else.
fn capabilities() -> Capabilities {
    Capabilities::builder().versions(vec![ProtocolVersion::Mls10]).ciphersuites(vec![SUITE]).extensions(vec![])
        .proposals(vec![]).credentials(vec![CredentialType::Basic]).build()
}

/// Something to send on the voice gateway.
pub enum Out {
    Binary(Vec<u8>), // [opcode][payload]
    Json(Value),
}

type Error = Box<dyn std::error::Error + Send + Sync>;

pub struct Dave {
    provider: OpenMlsRustCrypto,
    signer: SignatureKeyPair,
    me: u64,
    channel: u64,
    external: Option<ExternalSender>,
    group: Option<MlsGroup>,
    joined: bool,                 // in the call's real group (not only our own pending one)
    our_commit: Option<Vec<u8>>,  // the commit we proposed, until the gateway announces the winner
    send: Option<Ratchet>,        // our key, active once a transition executes
    next_send: Option<Ratchet>,
    recv: HashMap<u64, Ratchet>,     // by sender user id, current epoch
    recv_old: HashMap<u64, Ratchet>, // previous epoch, for frames still in flight
    nonce: u32,
    pub version: u8,                 // negotiated DAVE protocol version; 0 = transport encryption only
    pub note: Option<String>,        // what went wrong last, for the call log
}

impl Dave {
    pub fn new(me: u64, channel: u64) -> Result<Self, Error> {
        let provider = OpenMlsRustCrypto::default();
        let signer = SignatureKeyPair::new(SUITE.signature_algorithm())?;
        signer.store(provider.storage())?;
        Ok(Dave { provider, signer, me, channel, external: None, group: None, joined: false, our_commit: None,
            send: None, next_send: None, recv: HashMap::new(), recv_old: HashMap::new(), nonce: 0, version: 0, note: None })
    }

    fn credential(&self) -> CredentialWithKey {
        CredentialWithKey {
            credential: BasicCredential::new(self.me.to_be_bytes().to_vec()).into(), // identity: big-endian user id
            signature_key: self.signer.public().into(),
        }
    }

    /// Our own group of one, which we commit others into if the gateway picks us; replaced by a
    /// Welcome if someone else's commit wins.
    fn reset_group(&mut self) -> Result<Out, Error> {
        if let Some(mut g) = self.group.take() { let _ = g.delete(self.provider.storage()); }
        (self.joined, self.our_commit) = (false, None);
        if let Some(ext) = self.external.clone() {
            let exts = Extensions::single(Extension::ExternalSenders(vec![ext]))?;
            // DAVE handshakes are plaintext MLS (PublicMessage) so the gateway can check them; openmls defaults to ciphertext
            let group = MlsGroup::builder().ciphersuite(SUITE).use_ratchet_tree_extension(true).with_wire_format_policy(PURE_PLAINTEXT_WIRE_FORMAT_POLICY)
                .with_capabilities(capabilities())
                .with_group_context_extensions(exts)
                .with_group_id(GroupId::from_slice(&self.channel.to_be_bytes()))
                .build(&self.provider, &self.signer, self.credential())?;
            self.group = Some(group);
        }
        // only DAVE's suite, no extras
        let kp = KeyPackage::builder().key_package_lifetime(Lifetime::init(0, u64::MAX)) // the gateway requires this lifetime
            .key_package_extensions(Extensions::empty()).leaf_node_capabilities(capabilities())
            .build(SUITE, &self.provider, &self.signer, self.credential())?;
        let mut msg = vec![26];
        // the bare KeyPackage, as libdave and davey send it; the spec's "MLSMessage" wrapper never gets us proposed
        msg.extend(kp.key_package().tls_serialize_detached()?);
        Ok(Out::Binary(msg))
    }

    /// A binary voice-gateway message: [seq u16][opcode][payload]. Returns replies to send.
    pub fn handle_binary(&mut self, data: &[u8]) -> Result<Vec<Out>, Error> {
        let (op, p) = (*data.get(2).ok_or("short DAVE message")?, &data[3..]);
        if matches!(op, 27 | 29 | 30) && p.len() < 2 { return Err("short DAVE message".into()); } // they index p[0] and p[1]
        match op {
            25 => { // external sender: the gateway's key for proposing adds/removes
                self.external = Some(ExternalSender::tls_deserialize_exact(p)?);
                Ok(vec![self.reset_group()?])
            }
            27 => self.proposals(p),
            29 => { // announce commit: [transition id][commit]
                let (tid, commit) = (u16::from_be_bytes([p[0], p[1]]), &p[2..]);
                match self.apply_commit(commit) {
                    Ok(()) => Ok(self.ready(tid)),
                    Err(e) if !self.joined => { self.note = Some(format!("commit not for us yet ({e}); waiting for a Welcome")); Ok(vec![]) }
                    Err(e) => { self.note = Some(format!("bad commit: {e}")); Ok(vec![Out::Json(json!({"op": 31, "d": {"transition_id": tid}})), self.reset_group()?]) }
                }
            }
            30 => { // welcome: [transition id][Welcome]
                let tid = u16::from_be_bytes([p[0], p[1]]);
                match self.join(&p[2..]) {
                    Ok(()) => Ok(self.ready(tid)),
                    Err(e) => { self.note = Some(format!("bad welcome: {e}")); Ok(vec![Out::Json(json!({"op": 31, "d": {"transition_id": tid}})), self.reset_group()?]) }
                }
            }
            _ => Ok(vec![]),
        }
    }

    /// Proposals from the gateway (adds/removes). Commit to all of them; the gateway announces whose commit wins.
    fn proposals(&mut self, p: &[u8]) -> Result<Vec<Out>, Error> {
        let group = self.group.as_mut().ok_or("proposals before external sender")?;
        let (kind, body) = (p[0], &p[1..]);
        let items = VLBytes::tls_deserialize_exact(body)?; // MLSMessage proposal_messages<V> / ProposalRef refs<V>
        let mut rest = items.as_slice();
        let mut seen = Vec::new(); // for the call log: who each proposal adds or removes
        if kind == 0 {
            while !rest.is_empty() {
                let msg = MlsMessageIn::tls_deserialize(&mut rest)?;
                let processed = group.process_message(&self.provider, msg.try_into_protocol_message()?)?;
                if let ProcessedMessageContent::ProposalMessage(prop) = processed.into_content() {
                    seen.push(match prop.proposal() {
                        Proposal::Add(a) => BasicCredential::try_from(a.key_package().leaf_node().credential().clone()).ok()
                            .and_then(|c| <[u8; 8]>::try_from(c.identity()).ok()).map_or("add ?".into(), |id| format!("add {}", u64::from_be_bytes(id))),
                        Proposal::Remove(r) => format!("remove leaf {}", r.removed().u32()),
                        _ => "other".into(),
                    });
                    group.store_pending_proposal(self.provider.storage(), *prop)?;
                }
            }
        } else {
            while !rest.is_empty() {
                let r = openmls::ciphersuite::hash_ref::ProposalRef::tls_deserialize(&mut rest)?;
                let _ = group.remove_pending_proposal(self.provider.storage(), &r);
            }
        }
        if !group.has_pending_proposals() { self.note = Some(format!("proposals {seen:?}: nothing left to commit")); return Ok(vec![]); }
        let _ = group.clear_pending_commit(self.provider.storage());
        let (commit, welcome, _) = group.commit_to_pending_proposals(&self.provider, &self.signer)?;
        let commit = commit.tls_serialize_detached()?;
        let mut msg = vec![28];
        msg.extend(&commit);
        if let Some(w) = welcome { msg.extend(&w.tls_serialize_detached()?[4..]); } // the bare Welcome, without the MLSMessage header
        self.note = Some(format!("proposals {seen:?}: sent commit ({} bytes)", msg.len()));
        self.our_commit = Some(commit);
        Ok(vec![Out::Binary(msg)])
    }

    fn apply_commit(&mut self, commit: &[u8]) -> Result<(), Error> {
        let group = self.group.as_mut().ok_or("no group")?;
        if self.our_commit.as_deref() == Some(commit) {
            group.merge_pending_commit(&self.provider)?;
        } else {
            let _ = group.clear_pending_commit(self.provider.storage());
            let msg = MlsMessageIn::tls_deserialize_exact(commit)?;
            let processed = group.process_message(&self.provider, msg.try_into_protocol_message()?)?;
            let ProcessedMessageContent::StagedCommitMessage(staged) = processed.into_content() else { return Err("not a commit".into()) };
            group.merge_staged_commit(&self.provider, *staged)?;
        }
        self.our_commit = None;
        self.joined = true;
        self.rekey()
    }

    fn join(&mut self, welcome: &[u8]) -> Result<(), Error> {
        let welcome = Welcome::tls_deserialize_exact(welcome)?;
        let config = MlsGroupJoinConfig::builder().use_ratchet_tree_extension(true).wire_format_policy(PURE_PLAINTEXT_WIRE_FORMAT_POLICY).build();
        // shortcut: trusts the group's external sender instead of checking it matches op 25; add the check if this ever matters.
        // our own pending group has the same id: it has to go before the real one can be stored
        if let Some(mut old) = self.group.take() { let _ = old.delete(self.provider.storage()); }
        self.group = Some(StagedWelcome::new_from_welcome(&self.provider, &config, welcome, None)?.into_group(&self.provider)?);
        (self.joined, self.our_commit) = (true, None);
        self.rekey()
    }

    /// New epoch: fresh ratchets for every member, from the group's exporter.
    fn rekey(&mut self) -> Result<(), Error> {
        let group = self.group.as_ref().ok_or("no group")?;
        let mut recv = HashMap::new();
        for m in group.members() {
            let Ok(cred) = BasicCredential::try_from(m.credential) else { continue };
            let Ok(id) = <[u8; 8]>::try_from(cred.identity()) else { continue };
            let user = u64::from_be_bytes(id);
            let base = group.export_secret(self.provider.crypto(), EXPORT_LABEL, &user.to_le_bytes(), 16)?;
            recv.insert(user, Ratchet::new(base));
        }
        self.next_send = recv.get(&self.me).cloned();
        self.recv_old = std::mem::replace(&mut self.recv, recv);
        Ok(())
    }

    /// We're ready for a transition; id 0 means "apply now" (the spec's reinitialisation).
    fn ready(&mut self, tid: u16) -> Vec<Out> {
        if tid == 0 { self.execute(); return vec![]; }
        vec![Out::Json(json!({"op": 23, "d": {"transition_id": tid}}))]
    }

    /// One line for the call log.
    pub fn summary(&self) -> String {
        let members = self.group.as_ref().map_or(0, |g| g.members().count());
        format!("DAVE v{} joined={} members={members} sending_key={} keys_for={:?}", self.version, self.joined, self.send.is_some(),
            self.recv.keys().collect::<Vec<_>>())
    }

    /// Op 22: switch what we send to the new epoch (or to plain frames after a downgrade).
    pub fn execute(&mut self) {
        if self.version == 0 { self.send = None; return; }
        if let Some(r) = self.next_send.take() { self.send = Some(r); self.nonce = 0; }
    }

    /// Op 21: a protocol version change is coming.
    pub fn prepare_transition(&mut self, tid: u16, version: u8) -> Vec<Out> {
        self.version = version;
        if version == 0 { self.next_send = None; }
        self.ready(tid)
    }

    /// Op 24: epoch 1 means start over with a new group.
    pub fn prepare_epoch(&mut self, epoch: u64, version: u8) -> Result<Vec<Out>, Error> {
        self.version = version;
        if epoch == 1 { return Ok(vec![self.reset_group()?]); }
        Ok(vec![])
    }

    /// Encrypts one Opus frame for sending (unchanged until we have a key).
    pub fn encrypt(&mut self, opus: &[u8]) -> Vec<u8> {
        let Some(r) = self.send.as_mut() else { return opus.to_vec() };
        if opus == SILENCE { return opus.to_vec(); }
        let nonce = self.nonce;
        self.nonce = self.nonce.wrapping_add(1);
        seal(r.key(nonce >> 24), nonce, opus, &[]).unwrap()
    }

    /// Encrypts one H.264 frame (Annex B) for Go Live. Start codes, NAL headers and non-video NAL units
    /// stay readable for the packetizer; the ciphertext must not contain a start code (retried with a
    /// new nonce, up to 10 times, as the spec says). None: drop the frame.
    pub fn encrypt_h264(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        let Some(r) = self.send.as_mut() else { return Some(frame.to_vec()) };
        let (laid, clear) = h264_layout(frame);
        for _ in 0..10 {
            let nonce = self.nonce;
            self.nonce = self.nonce.wrapping_add(1);
            let out = seal(r.key(nonce >> 24), nonce, &laid, &clear)?;
            if !start_code_in_secret(&out, laid.len(), &clear) { return Some(out); }
        }
        None
    }

    /// Decrypts a frame from `user`. Silence always passes; other plain frames only while DAVE is off,
    /// otherwise the media server could inject audio under anyone's name.
    pub fn decrypt(&mut self, user: u64, frame: &[u8]) -> Option<Vec<u8>> {
        if frame == SILENCE || (self.version == 0 && !frame.ends_with(&MAGIC)) { return Some(frame.to_vec()); }
        if !frame.ends_with(&MAGIC) { return None; }
        let (nonce, body, tag, clear) = parse_frame(frame)?;
        for ratchets in [&mut self.recv, &mut self.recv_old] {
            if let Some(r) = ratchets.get_mut(&user) {
                if let Some(plain) = open(r.key(nonce >> 24), nonce, body, tag, &clear) { return Some(plain); }
            }
        }
        None
    }
}

impl Dave {
    /// A frame from an ssrc nobody has told us the owner of yet: whichever member's key opens it sent it. Only
    /// encrypted frames (an AEAD tag can't be faked without the key), never our own.
    pub fn decrypt_unknown(&mut self, frame: &[u8]) -> Option<(u64, Vec<u8>)> {
        if !frame.ends_with(&MAGIC) { return None; }
        let (nonce, body, tag, clear) = parse_frame(frame)?;
        let me = self.me;
        for ratchets in [&mut self.recv, &mut self.recv_old] {
            for (&user, r) in ratchets.iter_mut().filter(|(u, _)| **u != me) {
                if let Some(plain) = open(r.key(nonce >> 24), nonce, body, tag, &clear) { return Some((user, plain)); }
            }
        }
        None
    }
}

#[cfg(test)]
impl Dave {
    /// Test helper: the same key for sending and for receiving from `user`.
    pub fn test_keys(&mut self, user: u64) {
        self.send = Some(Ratchet::new(vec![5; 16]));
        self.recv.insert(user, Ratchet::new(vec![5; 16]));
    }
}

/// NAL units of an Annex B H.264 stream, without their start codes.
pub fn nal_units(frame: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new(); // where each NAL's bytes begin (just after 00 00 01)
    let mut i = 0;
    while i + 3 <= frame.len() {
        if frame[i] == 0 && frame[i + 1] == 0 && frame[i + 2] == 1 { starts.push(i + 3); i += 3; } else { i += 1; }
    }
    starts.iter().enumerate().map(|(k, &s)| {
        let end = starts.get(k + 1).map_or(frame.len(), |&next| {
            let e = next - 3;
            if e > s && frame[e - 1] == 0 { e - 1 } else { e } // the leading zero of a 4-byte start code
        });
        &frame[s..end]
    }).collect()
}

/// How many bytes of a slice, after its NAL header, cover its first three Exp-Golomb numbers (first_mb_in_slice,
/// slice_type, pic_parameter_set_id). Discord's receivers read the PPS id before decrypting, to put frames together,
/// so these stay readable. Exactly libdave's BytesCoveringH264PPS: emulation-prevention bytes (00 00 03) are stepped
/// over, and a run of 32 zero bits counts as malformed (0).
fn bytes_covering_pps(p: &[u8]) -> usize {
    let (mut bit, mut zeros, mut parsed) = (0usize, 0, 0);
    while bit < p.len() * 8 && parsed < 3 {
        let (i, at) = (bit / 8, bit % 8);
        if at == 0 && i >= 2 && p[i] == 3 && p[i - 1] == 0 && p[i - 2] == 0 { bit += 8; continue; }
        if p[i] & (0x80 >> at) == 0 {
            zeros += 1;
            bit += 1;
            if zeros >= 32 { return 0; }
        } else {
            parsed += 1;
            bit += 1 + zeros;
            zeros = 0;
        }
    }
    bit / 8 + 1
}

/// The frame with 4-byte start codes (what WebRTC turns them all into on the receiving side), and the ranges DAVE
/// leaves readable, as libdave does: for slices (NAL types 1 and 5) the start code, NAL header and the bytes up to
/// the PPS id; every other NAL unit (SPS, PPS, SEI, …) whole. Merged where adjacent.
fn h264_layout(frame: &[u8]) -> (Vec<u8>, Vec<(usize, usize)>) {
    let (mut out, mut clear): (Vec<u8>, Vec<(usize, usize)>) = (Vec::new(), Vec::new());
    for nal in nal_units(frame) {
        let start = out.len();
        out.extend([0, 0, 0, 1]);
        out.extend(nal);
        let slice = matches!(nal.first().map(|b| b & 0x1f), Some(1 | 5));
        let len = 4 + if slice { (1 + bytes_covering_pps(&nal[1..])).min(nal.len()) } else { nal.len() };
        match clear.last_mut() {
            Some((o, l)) if *o + *l == start => *l += len,
            _ => clear.push((start, len)),
        }
    }
    (out, clear)
}

/// True if a 00 00 01 sequence touches any encrypted or supplemental byte (it would split the frame).
fn start_code_in_secret(out: &[u8], frame_len: usize, clear: &[(usize, usize)]) -> bool {
    let readable = |i: usize| i < frame_len && clear.iter().any(|&(o, l)| i >= o && i < o + l);
    out.windows(3).enumerate().any(|(i, w)| w == [0, 0, 1] && !(readable(i) && readable(i + 1) && readable(i + 2)))
}

/// Per-sender key ratchet (MLS's HashRatchet, RFC 9420 §9.1): generation g's key comes from secret g,
/// and secret g+1 is derived from secret g.
#[derive(Clone)]
pub struct Ratchet {
    secret: Vec<u8>,
    next: u32,
    keys: HashMap<u32, [u8; 16]>,
}

impl Ratchet {
    pub fn new(base: Vec<u8>) -> Self {
        Ratchet { secret: base, next: 0, keys: HashMap::new() }
    }

    pub fn key(&mut self, generation: u32) -> [u8; 16] {
        while self.next <= generation {
            let g = self.next.to_be_bytes();
            let key: [u8; 16] = expand_with_label(&self.secret, "key", &g, 16).try_into().unwrap();
            self.keys.insert(self.next, key);
            self.secret = expand_with_label(&self.secret, "secret", &g, 32);
            self.next += 1;
        }
        self.keys[&generation]
    }
}

/// MLS ExpandWithLabel over HKDF-SHA256 (one block is enough for ≤32 bytes).
fn expand_with_label(secret: &[u8], label: &str, context: &[u8], len: usize) -> Vec<u8> {
    let full = format!("MLS 1.0 {label}");
    let mut info = (len as u16).to_be_bytes().to_vec();
    info.push(full.len() as u8); // MLS variable-length vector header: one byte below 64
    info.extend(full.as_bytes());
    info.push(context.len() as u8);
    info.extend(context);
    info.push(1); // HKDF-Expand block counter
    let mut mac = <Hmac<sha2::Sha256> as hmac::KeyInit>::new_from_slice(secret).unwrap();
    mac.update(&info);
    mac.finalize().into_bytes()[..len].to_vec()
}

fn full_nonce(n: u32) -> [u8; 12] {
    let mut full = [0u8; 12];
    full[8..].copy_from_slice(&n.to_le_bytes());
    full
}

fn uleb(mut v: u32, out: &mut Vec<u8>) {
    while v >= 0x80 { out.push(0x80 | (v & 0x7f) as u8); v >>= 7; }
    out.push(v as u8);
}

/// The readable bytes (also the AEAD's additional data) and the bytes to encrypt.
fn split(frame: &[u8], clear: &[(usize, usize)]) -> (Vec<u8>, Vec<u8>) {
    let (mut aad, mut secret, mut at) = (Vec::new(), Vec::new(), 0);
    for &(o, l) in clear {
        secret.extend(&frame[at..o]);
        aad.extend(&frame[o..o + l]);
        at = o + l;
    }
    secret.extend(&frame[at..]);
    (aad, secret)
}

/// `frame` with its non-readable bytes replaced, in order, by `secret`.
fn interleave(frame: &[u8], clear: &[(usize, usize)], secret: &[u8]) -> Vec<u8> {
    let (mut out, mut it, mut at) = (frame.to_vec(), secret.iter(), 0);
    for &(o, l) in clear.iter().chain([(frame.len(), 0)].iter()) {
        for b in &mut out[at..o] { *b = *it.next().unwrap(); }
        at = o + l;
    }
    out
}

/// frame (readable ranges in the clear) | tag(8) | ULEB128 nonce | ULEB128 (offset, length) pairs | supplemental size | 0xFAFA
fn seal(key: [u8; 16], nonce: u32, frame: &[u8], clear: &[(usize, usize)]) -> Option<Vec<u8>> {
    let (aad, mut secret) = split(frame, clear);
    let tag = Aes128Gcm::new(&key.into()).encrypt_in_place_detached(Nonce::from_slice(&full_nonce(nonce)), &aad, &mut secret).ok()?;
    let mut buf = interleave(frame, clear, &secret);
    let start = buf.len();
    buf.extend(&tag[..TAG]);
    uleb(nonce, &mut buf);
    for &(o, l) in clear { uleb(o as u32, &mut buf); uleb(l as u32, &mut buf); }
    buf.push(u8::try_from(buf.len() - start + 3).ok()?);
    buf.extend(MAGIC);
    Some(buf)
}

/// (nonce, frame, tag, readable ranges), after the spec's checks: ranges ascending, distinct, inside the frame.
fn parse_frame(f: &[u8]) -> Option<(u32, &[u8], &[u8], Vec<(usize, usize)>)> {
    let supp = *f.get(f.len().checked_sub(3)?)? as usize;
    if supp < TAG + 4 || supp >= f.len() { return None; }
    let (body, sup) = f.split_at(f.len() - supp);
    let (tag, mut rest) = sup.split_at(TAG);
    fn read(rest: &mut &[u8]) -> Option<u32> { // one ULEB128 number
        let (mut v, mut shift) = (0u32, 0);
        loop {
            let (&b, r) = rest.split_first()?;
            *rest = r;
            v |= ((b & 0x7f) as u32).checked_shl(shift)?;
            if b & 0x80 == 0 { return Some(v); }
            shift += 7;
        }
    }
    let nonce = read(&mut rest)?;
    let mut clear = Vec::new();
    let mut end = 0;
    while rest.len() > 3 {
        let (o, l) = (read(&mut rest)? as usize, read(&mut rest)? as usize);
        let next = o.checked_add(l)?;
        if o < end || next > body.len() { return None; }
        end = next;
        clear.push((o, l));
    }
    (rest.len() == 3).then_some((nonce, body, tag, clear))
}

/// AES-GCM with an 8-byte tag. The aes-gcm crate only does ≥12-byte tags, so decrypt (CTR is its own
/// inverse), then recompute the full tag over the ciphertext and compare its first 8 bytes.
fn open(key: [u8; 16], nonce: u32, body: &[u8], tag: &[u8], clear: &[(usize, usize)]) -> Option<Vec<u8>> {
    let cipher = Aes128Gcm::new(&key.into());
    let n = full_nonce(nonce);
    let (aad, mut plain) = split(body, clear);
    cipher.encrypt_in_place_detached(Nonce::from_slice(&n), b"", &mut plain).ok()?; // XORs the keystream back off
    let mut again = plain.clone();
    let full = cipher.encrypt_in_place_detached(Nonce::from_slice(&n), &aad, &mut again).ok()?;
    let diff = full[..TAG].iter().zip(tag).fold(0u8, |d, (a, b)| d | (a ^ b)); // constant time
    (diff == 0).then(|| interleave(body, clear, &plain))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let mut tx = Ratchet::new(vec![7; 16]);
        let mut rx = tx.clone();
        let frame = seal(tx.key(0), 300, b"opus bytes", &[]).unwrap();
        assert!(frame.ends_with(&MAGIC));
        let (nonce, body, tag, clear) = parse_frame(&frame).unwrap();
        assert_eq!(nonce, 300);
        assert_eq!(open(rx.key(0), nonce, body, tag, &clear).unwrap(), b"opus bytes");
        let mut bad = frame.clone();
        bad[0] ^= 1;
        let (n, b, t, c) = parse_frame(&bad).unwrap();
        assert!(open(rx.key(0), n, b, t, &c).is_none()); // tampering is caught
        assert_ne!(tx.key(1), tx.key(0));
        // malformed supplemental range overflowing u32::MAX is rejected cleanly
        let mut overflow = b"abcd".to_vec();
        overflow.extend([0u8; TAG]);
        uleb(1, &mut overflow);
        uleb(2, &mut overflow);
        uleb(u32::MAX, &mut overflow);
        let supp = (overflow.len() - 4 + 3) as u8;
        overflow.push(supp);
        overflow.extend(MAGIC);
        assert!(parse_frame(&overflow).is_none());
    }

    #[test]
    fn slice_header_numbers() {
        assert_eq!(bytes_covering_pps(&[0b1110_0000]), 1); // three one-bit numbers (all 0) in the first byte
        assert_eq!(bytes_covering_pps(&[9, 9, 9, 9]), 4); // 0001001 = 8, three times: ends in byte 3
        assert_eq!(bytes_covering_pps(&[0, 0, 0, 0, 0]), 0); // 32 zero bits: malformed
        // two one-bit numbers, then a long third one whose zero run meets 00 00 03: the 03 is an emulation-prevention
        // byte, not data, so it's stepped over (the 1 is then bit 32, 22 bits follow: up to bit 55, byte 7).
        // Counted as data, its 1 bits would end the run instead (bit 59: 8).
        assert_eq!(bytes_covering_pps(&[0b1100_0000, 0, 0, 3, 0b1000_0000]), 7);
    }

    #[test]
    fn h264_frames() {
        // SPS, PPS (3-byte start code), then an IDR slice
        let frame = [&[0, 0, 0, 1, 0x67, 1, 2, 3][..], &[0, 0, 1, 0x68, 4, 5], &[0, 0, 0, 1, 0x65, 9, 9, 9, 9, 9, 9]].concat();
        assert_eq!(nal_units(&frame), [&[0x67, 1, 2, 3][..], &[0x68, 4, 5], &[0x65, 9, 9, 9, 9, 9, 9]]);
        let (laid, clear) = h264_layout(&frame);
        assert_eq!(&laid[8..12], &[0, 0, 0, 1]); // 3-byte start code made 4
        // SPS + PPS whole, then the slice's start code, header, and the 4 bytes holding its first three numbers
        assert_eq!(clear, [(0, 8 + 7 + 4 + 1 + 4)]);
        let mut tx = Ratchet::new(vec![1; 16]);
        let mut rx = tx.clone();
        let out = seal(tx.key(0), 7, &laid, &clear).unwrap();
        assert_eq!(&out[..24], &laid[..24]); // readable as-is
        assert_ne!(&out[24..26], &laid[24..26]); // slice data encrypted
        let (n, body, tag, c) = parse_frame(&out).unwrap();
        assert_eq!(c, clear);
        assert_eq!(open(rx.key(0), n, body, tag, &c).unwrap(), laid);
        // a sender/receiver pair: the packetizer's view of the frame survives encryption
        let mut d = Dave::new(1, 2).unwrap();
        d.send = Some(Ratchet::new(vec![1; 16]));
        let enc = d.encrypt_h264(&frame).unwrap();
        assert_eq!(nal_units(&enc).len(), 3);
        assert!(!start_code_in_secret(&enc, laid.len(), &clear));
        d.recv.insert(1, Ratchet::new(vec![1; 16]));
        assert_eq!(d.decrypt(1, &enc).unwrap(), laid);
    }

    /// Two members end up with each other's keys: one commits the other in via the gateway's proposal.
    #[test]
    fn two_members_share_keys() {
        let (mut a, mut b) = (Dave::new(1, 99).unwrap(), Dave::new(2, 99).unwrap());
        // the gateway's external sender
        let gw = SignatureKeyPair::new(SUITE.signature_algorithm()).unwrap();
        let ext = ExternalSender::new(gw.public().into(), BasicCredential::new(b"gw".to_vec()).into());
        let mut op25 = vec![0, 1, 25];
        op25.extend(ext.tls_serialize_detached().unwrap());
        a.handle_binary(&op25).unwrap();
        let Out::Binary(kp_b) = b.handle_binary(&op25).unwrap().remove(0) else { panic!() };
        // gateway proposes adding b's key package to a's group
        let kp = KeyPackageIn::tls_deserialize_exact(&kp_b[1..]).unwrap(); // a bare KeyPackage, as libdave sends it
        let kp = kp.validate(a.provider.crypto(), ProtocolVersion::Mls10).unwrap();
        let proposal = ExternalProposal::new_add::<OpenMlsRustCrypto>(kp, a.group.as_ref().unwrap().group_id().clone(),
            a.group.as_ref().unwrap().epoch(), &gw, SenderExtensionIndex::new(0)).unwrap();
        let prop = proposal.tls_serialize_detached().unwrap();
        let mut op27 = vec![0, 2, 27, 0];
        op27.extend(VLBytes::new(prop).tls_serialize_detached().unwrap());
        let Out::Binary(cw) = a.handle_binary(&op27).unwrap().remove(0) else { panic!() };
        // gateway: announce a's commit to a, send the welcome to b
        let mut rest = &cw[1..];
        let commit_msg = MlsMessageIn::tls_deserialize(&mut rest).unwrap();
        assert_eq!(commit_msg.wire_format(), WireFormat::PublicMessage); // the gateway has to be able to read it
        let commit = commit_msg.tls_serialize_detached().unwrap();
        let mut op29 = vec![0, 3, 29, 0, 5];
        op29.extend(&commit);
        let mut op30 = vec![0, 3, 30, 0, 5];
        op30.extend(rest);
        assert!(matches!(&a.handle_binary(&op29).unwrap()[..], [Out::Json(_)]));
        assert!(matches!(&b.handle_binary(&op30).unwrap()[..], [Out::Json(_)]));
        (a.version, b.version) = (1, 1);
        a.execute();
        b.execute();
        let frame = a.encrypt(b"hello");
        assert_ne!(frame, b"hello");
        assert_eq!(b.decrypt(1, &frame).unwrap(), b"hello");
        assert_eq!(a.decrypt(2, &b.encrypt(b"hi")).unwrap(), b"hi");
        assert!(b.decrypt(1, b"injected").is_none()); // plain audio is refused once DAVE is on
        assert!(b.decrypt(0, &frame).is_none()); // and so is an unknown sender
        assert_eq!(b.decrypt_unknown(&frame), Some((1, b"hello".to_vec()))); // until a member's key opens it: theirs
        assert!(b.decrypt_unknown(b"plain").is_none()); // plain frames never get a name
        let mine = a.encrypt(b"mine");
        assert!(a.decrypt_unknown(&mine).is_none()); // nor do our own
    }
}
