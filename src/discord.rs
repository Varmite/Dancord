//! Discord gateway (websocket) + REST, all on plain threads. Results go to the UI over an mpsc channel.

use eframe::egui::Context;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
use tungstenite::{Message, stream::MaybeTlsStream};

const API: &str = "https://discord.com/api/v10";
const GATEWAY: &str = "wss://gateway.discord.gg/?v=10&encoding=json&compress=zlib-stream";
// GUILDS | GUILD_VOICE_STATES | GUILD_MESSAGES | GUILD_MESSAGE_REACTIONS | GUILD_MESSAGE_TYPING | DIRECT_MESSAGES
// | DIRECT_MESSAGE_REACTIONS | DIRECT_MESSAGE_TYPING | MESSAGE_CONTENT (bots only: user tokens get everything)
const INTENTS: u64 = 1 | 128 | 512 | 1024 | 2048 | 4096 | 8192 | 16384 | 32768;

pub struct Guild {
    pub id: String,
    pub name: String,
    pub icon: String, // CDN URL, empty if the server has none
    pub channels: Vec<Channel>,
    pub emojis: Vec<Emoji>,
    pub stickers: Vec<Sticker>,
    pub roles: HashMap<String, (String, Option<u32>)>, // role id -> (name, colour): the member list's group headers and name colours
    pub owner: String, // the owner's user id: a crown by their name in the member list
}

pub struct Channel {
    pub id: String,
    pub name: String,
    pub icon: String,    // DMs: the person's avatar or the group's icon; empty for server channels
    pub user_id: String, // 1:1 DMs: who it's with, for their online status
    pub voice: bool,     // a server voice channel: clicking joins it
    pub members: Vec<String>, // group DMs: the other people's user ids (not us); empty otherwise
    pub owner: String,        // group DMs: whose group it is; empty otherwise
    pub category: String,     // server channels: the category's name, a header in the list; empty outside one
}

pub struct Emoji {
    pub id: String,
    pub name: String,
    pub code: String, // what goes in a message: <:name:id> or <a:name:id>
    pub url: String,
    pub animated: bool,
}

pub struct Sticker {
    pub id: String,
    pub name: String,
    pub url: String,
    pub link: String, // FakeNitro: the sticker as an image link, for where it can't be used
}

pub struct Msg {
    pub id: String,
    pub channel_id: String,
    pub author_id: String,
    pub author: String,   // display name
    pub username: String, // the @handle
    pub avatar: String,   // CDN URL of the author's profile picture
    pub content: String,
    pub raw: String, // the text as Discord has it (<@id> mentions): what editing starts from
    pub when: i64, // unix seconds; formatted at display time (12/24-hour setting)
    pub dm: bool,            // gateway messages: sent in a DM or group DM (REST history has no guild_id, so it says true)
    pub mentioned: Vec<String>, // user ids @mentioned
    pub media: Vec<Media>,
    pub attachments: usize,  // how many leading entries in `media` are attachments/stickers (preserved on partial embed updates)
    pub edited: Option<i64>, // unix seconds of the last edit
    pub deleted: bool,         // only kept (and shown) with MessageLogger
    pub history: Vec<String>,  // earlier versions, kept with MessageLogger
    pub reply: Option<Reply>, // the message this answers
    pub forwarded: bool, // passed on from another chat: the content and media are that message's
    pub reactions: Vec<Reaction>,
    pub kind: u64, // Discord message type: 0/19/20/23 are normal; others are system lines ("started a call", …)
}

#[derive(Debug, PartialEq)]
pub struct Reply {
    pub id: String,
    pub author: String,
    pub text: String,
}

#[derive(Clone)]
pub struct Reaction {
    pub key: String,   // for the API: the emoji itself, or name:id for custom ones
    pub emoji: String, // what to draw: the emoji, or :name: for custom ones
    pub url: String,   // custom emoji picture; empty for Unicode
    pub count: u32,
    pub me: bool,
}

fn reaction_of(e: &Value) -> Reaction {
    let (name, id) = (s(&e["name"]), e["id"].as_str());
    match id {
        Some(id) => Reaction { key: format!("{name}:{id}"), emoji: format!(":{name}:"), url: emoji_url(id, e["animated"].as_bool() == Some(true)), count: 0, me: false },
        None => Reaction { key: name.clone(), emoji: name, url: String::new(), count: 0, me: false },
    }
}

/// `<@id>` mentions become @name, using the people the message itself lists. For `markdown::parse` (or `plain`).
fn name_mentions(content: &str, mentions: &Value) -> String {
    let mut out = content.to_owned();
    for u in mentions.as_array().into_iter().flatten() {
        let (id, name) = (s(&u["id"]), crate::markdown::literal(&user_name(u)));
        out = out.replace(&format!("<@{id}>"), &format!("@{name}")).replace(&format!("<@!{id}>"), &format!("@{name}"));
    }
    out
}

#[derive(Clone, Default)]
pub struct Presence {
    pub status: String,         // online / idle / dnd / offline
    pub platforms: Vec<String>, // desktop / mobile / web, where they're signed in
    pub activity: String,       // custom status, or "Playing …" / "Listening to …"
}

/// Something shown under a message's text. `w`/`h` are the source size, for the layout.
pub enum Media {
    Image { url: String, full: String, w: f32, h: f32, link: String }, // `full`: for the in-app viewer; `link`: "open in browser"
    Video { thumb: String, src: String, w: f32, h: f32, link: String }, // src: the MP4 to play in place; empty: open link (YouTube & co.)
    Voice { url: String, secs: f32, wave: Vec<u8> },
    File { name: String, url: String, size: u64 },
    Audio { name: String, url: String, size: u64 }, // a music/sound file, played in place
    // link previews: `thumb` is the small picture top-right, `big` the large image or video under the text
    Spoiler(Box<Media>), // covered until it's clicked
    Embed { site: String, author: String, title: String, url: String, desc: String, color: Option<u32>, thumb: String, big: Option<Box<Media>> },
}

pub struct Gif {
    pub preview: String,
    pub url: String, // sending this link makes Discord embed the GIF
    pub w: f32,
    pub h: f32,
}

/// Piece of text: plain text, a custom emoji, or a Unicode emoji (both drawn as images).
#[derive(Debug, PartialEq)]
pub enum Seg<'a> {
    Text(&'a str),
    Emoji { name: &'a str, url: String },
    Unicode(&'a str),
}

pub enum Ev {
    Ready { me: String, me_id: String, avatar: String, status: String, nitro: bool, guilds: Vec<Guild>, presences: Vec<(String, Presence)>, live: bool }, // live: not the cached one
    Presence(String, Presence), // user id
    Guild(Guild),
    GuildUpdate(Guild),
    ChannelUpsert { guild_id: Option<String>, channel: Channel },
    ChannelDelete { guild_id: Option<String>, id: String },
    Message(Msg),
    Edit(Value), // raw MESSAGE_UPDATE payload (may be partial, e.g. unfurled embeds only)
    Edited(Value), // our own edit went through: the message as it is now
    Delete { channel_id: String, id: String },
    History(String, Result<Vec<Msg>, String>), // a channel's latest messages, or why they couldn't load
    Status(String),
    Log(String), // diagnostics: written to dancord.log only
    Update(crate::update::Release), // a newer Dancord is on GitHub
    UpdateNote(String), // how a Check for Updates went, for the settings page
    Sound(crate::sound::Sfx), // a call thread wants a sound played (someone started watching our stream)
    MemberList { guild_id: String, ops: Vec<ListOp>, counts: (u64, u64) }, // changes to a server's member list (GUILD_MEMBER_LIST_UPDATE), and how many are online and in all
    AuthFailed,
    Token(String),              // a login method produced a token
    Mfa(String),                // email login needs a 2FA code; holds the ticket
    Qr(usize, Vec<bool>),       // QR code to show: width, dark modules
    QrUser(String),             // QR scanned, waiting for confirmation on the phone
    Gifs(Vec<Gif>),             // GIF search results
    // calls
    Users(Vec<(String, String, String, String)>), // (id, display name, username, avatar) of people we may need to show or @mention
    Relationships(Vec<(String, u8)>), // everyone we're friends with, blocked or have a request with: (user id, type), from READY
    Relationship { id: String, kind: Option<u8> }, // one changed; None: gone (unfriended, request ignored or cancelled)
    FriendRequest(Result<String, String>), // how sending one went, in words for the Add Friend page
    VoiceState { user_id: String, guild_id: Option<String>, channel_id: Option<String>, session_id: String, flags: VoiceFlags }, // channel None: left; guild None: a DM call
    StreamCreate { key: String, rtc_server_id: String },          // a Go Live stream we start or watch has a media server
    StreamServer { key: String, endpoint: String, token: String },
    StreamDelete(String),
    VoiceServer { token: String, endpoint: String, server_id: String },         // where to connect for our call
    Call { channel_id: String, ringing: Vec<String> }, // a DM call started or changed; `ringing`: whose phone rings
    CallEnd(String),
    Older(String, String, Result<Vec<Msg>, String>),  // (channel, message id, the history before it)
    Around { channel: String, id: String, list: Result<Vec<Msg>, String> }, // the messages around one we're jumping to
    Found(u64, Result<(u64, Vec<Msg>), String>), // search results: (which search, (how many in all, this page))
    Profile(Profile),
    DmOpened(Channel),
    Typing { channel_id: String, user_id: String },
    React { channel_id: String, message_id: String, user_id: String, reaction: Reaction, add: bool },
    Pins(String, Result<Vec<Msg>, String>), // a channel's pinned messages, newest first, or why they couldn't load
    GuildGone(String), // we left a server, or were kicked or banned from it (not: it went down for a while)
    Invite(String, Result<Invite, String>), // an invite looked up: (code, what it leads to, or why not)
    UploadFailed { channel: String, content: String, files: Vec<std::path::PathBuf>, error: String }, // handed back so nothing is lost
    Joined(String, Result<String, String>), // joining by invite went: (code, the server's id, or why not)
    InviteMade(String, Result<String, String>), // Invite People: (server id, the invite link, or why not)
}

pub type Ws = tungstenite::WebSocket<MaybeTlsStream<std::net::TcpStream>>;

/// Short read timeout so one thread can both read, heartbeat, and react promptly to outgoing commands / exit.
pub fn set_read_timeout(ws: &mut Ws) -> std::io::Result<()> {
    let t = Some(Duration::from_millis(100));
    match ws.get_mut() {
        MaybeTlsStream::Plain(s) => s.set_read_timeout(t),
        MaybeTlsStream::Rustls(s) => s.sock.set_read_timeout(t),
        _ => Ok(()),
    }
}

pub fn is_timeout(e: &tungstenite::Error) -> bool {
    matches!(e, tungstenite::Error::Io(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut))
}

pub fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_owned()
}

fn user_name(u: &Value) -> String {
    u["global_name"].as_str().or(u["username"].as_str()).unwrap_or("?").to_owned()
}

/// The user's profile picture, or Discord's default one when they have none.
fn avatar_url(u: &Value) -> String {
    let id = s(&u["id"]);
    if let Some(hash) = u["avatar"].as_str() {
        return format!("https://cdn.discordapp.com/avatars/{id}/{hash}.png?size=64"); // .png also works for animated ones
    }
    // new usernames: (id >> 22) % 6; legacy "name#1234": discriminator % 5
    let n = match s(&u["discriminator"]).parse::<u64>() {
        Ok(d) if d != 0 => d % 5,
        _ => (id.parse::<u64>().unwrap_or(0) >> 22) % 6,
    };
    format!("https://cdn.discordapp.com/embed/avatars/{n}.png")
}

fn unix(v: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(v.as_str()?).ok().map(|t| t.timestamp())
}

fn parse_msg(v: &Value) -> Msg {
    let when = unix(&v["timestamp"]).unwrap_or(0);
    let snapshot = &v["message_snapshots"][0]["message"]; // a forward: empty itself, with the original in here
    let forwarded = snapshot.is_object();
    let body = if forwarded { snapshot } else { v };
    let (content, media, attachments) = parse_body_parts(body);
    let r = &v["referenced_message"];
    let reply = r.is_object().then(|| Reply { id: s(&r["id"]), author: user_name(&r["author"]), text: name_mentions(&s(&r["content"]), &r["mentions"]) });
    let reactions = v["reactions"].as_array().into_iter().flatten().map(|x| Reaction {
        count: x["count"].as_u64().unwrap_or(1) as u32, me: x["me"].as_bool() == Some(true), ..reaction_of(&x["emoji"])
    }).collect();
    Msg { id: s(&v["id"]), channel_id: s(&v["channel_id"]), author_id: s(&v["author"]["id"]), author: user_name(&v["author"]),
        username: s(&v["author"]["username"]), avatar: avatar_url(&v["author"]), content: name_mentions(&content, &body["mentions"]), raw: s(&body["content"]), when, media, forwarded,
        attachments, dm: v["guild_id"].is_null(), mentioned: v["mentions"].as_array().into_iter().flatten().map(|u| s(&u["id"])).collect(),
        edited: unix(&v["edited_timestamp"]), deleted: false, history: Vec::new(), reply, reactions, kind: v["type"].as_u64().unwrap_or(0) }
}

fn parse_attachments(v: &Value) -> Vec<Media> {
    let mut media: Vec<Media> = v["attachments"].as_array().into_iter().flatten().map(|a| {
        let m = parse_attachment(a);
        if a["filename"].as_str().is_some_and(|n| n.starts_with("SPOILER_")) { Media::Spoiler(Box::new(m)) } else { m }
    }).collect();
    for st in v["sticker_items"].as_array().into_iter().flatten() {
        if let Some(url) = sticker_url(&s(&st["id"]), st["format_type"].as_u64().unwrap_or(1)) {
            media.push(Media::Image { full: url.clone(), link: url.clone(), url, w: 160.0, h: 160.0 });
        }
    }
    media
}

fn parse_embeds(embeds: &Value, raw_content: &str) -> (bool, Vec<Media>) {
    let (mut hide_link, mut out) = (false, Vec::new());
    for e in embeds.as_array().into_iter().flatten() {
        let e_url = s(&e["url"]);
        // FakeNitro emoji links render inline via `segments()`, so drop Discord's duplicate image embed.
        if e["type"].as_str() == Some("image") && fake_emoji_url(&e_url).is_some() && raw_content.contains(&e_url) { continue; }
        if let Some(m) = parse_embed(e) {
            if matches!(e["type"].as_str(), Some("gifv" | "image")) && !e_url.is_empty() && raw_content.trim() == e_url { hide_link = true; }
            out.push(if crate::markdown::in_spoiler(raw_content, &e_url) { Media::Spoiler(Box::new(m)) } else { m });
        }
    }
    (hide_link, out)
}

/// A message's text, its attachments + embeds, and the leading attachment/sticker count.
fn parse_body_parts(v: &Value) -> (String, Vec<Media>, usize) {
    let raw = s(&v["content"]);
    let mut media = parse_attachments(v);
    let attachments = media.len();
    let (hide_link, embeds) = parse_embeds(&v["embeds"], &raw);
    media.extend(embeds);
    (if hide_link { String::new() } else { raw }, media, attachments)
}

#[cfg(test)]
fn parse_body(v: &Value) -> (String, Vec<Media>) {
    let (c, m, _) = parse_body_parts(v);
    (c, m)
}

/// Applies a `MESSAGE_UPDATE` payload `d` to an existing `Msg`, handling partial embed-unfurl updates without
/// losing attachments, falsely marking GIF embeds as `(edited)`, or leaving raw `<#id>` channel mentions.
pub fn apply_edit(m: &mut Msg, d: &Value, keep_history: bool, mut name_channels: impl FnMut(&mut String)) {
    if m.forwarded { return; } // forwards can't be edited, and an update's own content is empty
    if d.get("content").is_some() {
        let new_raw = s(&d["content"]);
        if new_raw != m.raw {
            let mut shown = name_mentions(&new_raw, &d["mentions"]);
            name_channels(&mut shown);
            let old = std::mem::replace(&mut m.content, shown);
            if keep_history && !old.is_empty() && old != m.content { m.history.push(old); }
            m.raw = new_raw;
            m.edited.get_or_insert(chrono::Utc::now().timestamp());
        }
    }
    if let Some(t) = unix(&d["edited_timestamp"]) { m.edited = Some(t); }
    let has_att = d.get("attachments").is_some() || d.get("sticker_items").is_some();
    let has_emb = d.get("embeds").is_some();
    if has_att || has_emb {
        let old_embeds = m.media.split_off(m.attachments.min(m.media.len()));
        if has_att {
            m.media = parse_attachments(d);
            m.attachments = m.media.len();
        }
        if has_emb {
            let (hide_link, embeds) = parse_embeds(&d["embeds"], &m.raw);
            if hide_link { m.content.clear(); }
            m.media.extend(embeds);
        } else {
            m.media.extend(old_embeds);
        }
    }
}

fn dims(v: &Value) -> (f32, f32) {
    (v["width"].as_f64().unwrap_or(400.0) as f32, v["height"].as_f64().unwrap_or(300.0) as f32)
}

/// Display size: the source scaled down (never up) to fit 400×300.
pub fn fit(w: f32, h: f32) -> (f32, f32) {
    let k = (400.0 / w).min(300.0 / h).min(1.0);
    ((w * k).max(1.0), (h * k).max(1.0))
}

fn with_query(url: &str, q: &str) -> String {
    format!("{url}{}{q}", if url.contains('?') { '&' } else { '?' })
}

/// Discord's media proxy resizes on request; fetching at display size keeps big photos out of memory.
fn sized(proxy_url: &str, w: f32, h: f32) -> String {
    let (dw, dh) = fit(w, h);
    with_query(proxy_url, &format!("width={}&height={}", (dw * 2.0) as u32, (dh * 2.0) as u32)) // 2× for high-DPI screens
}

/// Audio files Discord gave no audio/* type for (it often has none for .opus, .flac, .m4a...).
fn is_audio_name(name: &str) -> bool {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "mp3" | "wav" | "flac" | "ogg" | "oga" | "opus" | "m4a" | "aac" | "alac" | "aif" | "aiff" | "caf" | "mka" | "mp2" | "mp1" | "wave")
}

fn parse_attachment(a: &Value) -> Media {
    let (url, proxy, kind) = (s(&a["url"]), s(&a["proxy_url"]), s(&a["content_type"]));
    let (w, h) = dims(a);
    if a["flags"].as_u64().unwrap_or(0) & 8192 != 0 || a["waveform"].is_string() { // IS_VOICE_MESSAGE
        use base64::Engine;
        let wave = base64::engine::general_purpose::STANDARD.decode(s(&a["waveform"])).unwrap_or_default();
        return Media::Voice { url, secs: a["duration_secs"].as_f64().unwrap_or(0.0) as f32, wave };
    }
    match kind.split('/').next() {
        Some("image") if kind == "image/gif" => Media::Image { url: proxy.clone(), full: proxy, w, h, link: url }, // resizing would drop the animation
        Some("image") => Media::Image { url: sized(&proxy, w, h), full: proxy, w, h, link: url },
        Some("video") => Media::Video { thumb: with_query(&proxy, "format=jpeg"), src: url.clone(), w, h, link: url }, // the proxy serves a frame
        Some("audio") => Media::Audio { name: s(&a["filename"]), url, size: a["size"].as_u64().unwrap_or(0) },
        _ if is_audio_name(&s(&a["filename"])) => Media::Audio { name: s(&a["filename"]), url, size: a["size"].as_u64().unwrap_or(0) },
        _ => Media::File { name: s(&a["filename"]), url, size: a["size"].as_u64().unwrap_or(0) },
    }
}

fn parse_embed(e: &Value) -> Option<Media> {
    let link = s(&e["url"]);
    let thumb = &e["thumbnail"];
    let (w, h) = dims(if e["video"].is_object() { &e["video"] } else { thumb });
    match e["type"].as_str()? {
        "image" => {
            let proxy = s(&thumb["proxy_url"]);
            let url = if link.contains(".gif") || proxy.contains(".gif") { proxy.clone() } else { sized(&proxy, w, h) };
            Some(Media::Image { url, full: proxy, w, h, link })
        }
        "gifv" => Some(match gif_of(&s(&e["video"]["url"])) {
            Some(url) => Media::Image { full: url.clone(), url, w, h, link },
            None => Media::Video { thumb: s(&thumb["proxy_url"]), src: s(&e["video"]["url"]), w, h, link },
        }),
        // YouTube & co.: a card with the channel and title over the playable still, as Discord shows it
        "video" if thumb.is_object() => Some(Media::Embed { site: s(&e["provider"]["name"]), author: s(&e["author"]["name"]), title: s(&e["title"]),
            url: link.clone(), desc: String::new(), color: e["color"].as_u64().map(|c| c as u32), thumb: String::new(),
            big: Some(Box::new(Media::Video { thumb: s(&thumb["proxy_url"]), src: String::new(), w, h, link })) }),
        "rich" | "link" | "article" if e["title"].is_string() || e["description"].is_string() || e["image"].is_object() => {
            let img = &e["image"];
            let big = img.is_object().then(|| {
                let ((iw, ih), proxy) = (dims(img), s(&img["proxy_url"]));
                Box::new(Media::Image { url: sized(&proxy, iw, ih), full: proxy, w: iw, h: ih, link: s(&img["url"]) })
            });
            Some(Media::Embed { site: s(&e["provider"]["name"]), author: s(&e["author"]["name"]), title: s(&e["title"]), url: link,
                desc: s(&e["description"]), color: e["color"].as_u64().map(|c| c as u32), thumb: s(&thumb["proxy_url"]), big })
        }
        _ => None,
    }
}

/// Tenor and Giphy serve each clip as a GIF too, which egui can animate (it can't play their MP4).
// shortcut: relies on their URL schemes; anything else (or a changed scheme) gets a still thumbnail instead.
fn gif_of(mp4: &str) -> Option<String> {
    if mp4.contains("tenor.com/") && mp4.contains("AAAPo/") {
        return Some(mp4.replacen("AAAPo/", "AAAAC/", 1).replace(".mp4", ".gif"));
    }
    (mp4.contains("giphy.com/") && mp4.ends_with(".mp4")).then(|| mp4.replace(".mp4", ".gif"))
}

fn emoji_url(id: &str, animated: bool) -> String {
    format!("https://cdn.discordapp.com/emojis/{id}.{}?size=48", if animated { "gif" } else { "png" })
}

fn emoji_link(id: &str, name: &str, animated: bool) -> String {
    format!("https://cdn.discordapp.com/emojis/{id}.{}?size=48&name={name}", if animated { "gif" } else { "webp" })
}

/// Sticker CDN image URL; returns None for Lottie (format_type == 3).
// shortcut: Lottie vector stickers (format_type 3) are skipped; add a Lottie renderer if needed.
fn sticker_url(id: &str, format_type: u64) -> Option<String> {
    if id.is_empty() || format_type == 3 { return None; }
    let ext = if format_type == 4 { "gif" } else { "png" };
    Some(format!("https://media.discordapp.net/stickers/{id}.{ext}?size=160"))
}

/// Recognises a FakeNitro emoji CDN URL and returns `(name, render_url)`.
pub fn fake_emoji_url(url: &str) -> Option<(&str, String)> {
    let rest = url.strip_prefix("https://cdn.discordapp.com/emojis/")
        .or_else(|| url.strip_prefix("https://media.discordapp.net/emojis/"))?;
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (id, ext) = path.split_once('.')?;
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) || !matches!(ext, "png" | "webp" | "gif") { return None; }
    let animated = ext == "gif" || query.split('&').any(|p| p == "animated=true");
    let name = query.split('&').find_map(|p| p.strip_prefix("name=")).filter(|n| !n.is_empty()).unwrap_or("emoji");
    Some((name, emoji_url(id, animated)))
}

pub fn custom_emoji_at(s: &str) -> Option<(usize, &str, &str, bool)> {
    let (animated, body) = match s.strip_prefix("<a:") { Some(b) => (true, b), None => (false, s.strip_prefix("<:")?) };
    let end = body.find('>')?;
    let (name, id) = body[..end].split_once(':')?;
    let ok = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
    ok.then(|| (s.len() - body.len() + end + 1, name, id, animated))
}

/// FakeNitro: replaces custom emoji codes (`<:name:id>`, `<a:name:id>`) that `usable(id, animated)` rejects
/// with CDN image links — raw URL when the message is only emoji, or `[name](url)` inside a sentence.
pub fn fake_nitro_rewrite(text: &str, usable: impl Fn(&str, bool) -> bool) -> String {
    let has_other_text = text.split('`').enumerate().any(|(idx, part)| {
        if idx % 2 == 1 { return !part.trim().is_empty(); }
        let mut i = 0;
        while i < part.len() {
            if part.as_bytes()[i] == b'<' && let Some((len, _, _, _)) = custom_emoji_at(&part[i..]) { i += len; continue; }
            let ch = part[i..].chars().next().unwrap();
            if !ch.is_whitespace() { return true; }
            i += ch.len_utf8();
        }
        false
    });
    text.split('`').enumerate().map(|(idx, part)| {
        if idx % 2 == 1 { return part.to_owned(); }
        let (mut out, mut i) = (String::with_capacity(part.len()), 0);
        while let Some(off) = part[i..].find('<') {
            let at = i + off;
            out.push_str(&part[i..at]);
            if let Some((len, name, id, animated)) = custom_emoji_at(&part[at..]) {
                if usable(id, animated) {
                    out.push_str(&part[at..at + len]);
                } else {
                    let link = emoji_link(id, name, animated);
                    if has_other_text { out.push_str(&format!("[{name}]({link})")); } else { out.push_str(&link); }
                }
                i = at + len;
            } else {
                out.push('<');
                i = at + 1;
            }
        }
        out.push_str(&part[i..]);
        out
    }).collect::<Vec<_>>().join("`")
}

/// The Twemoji picture for one grapheme, if it's an emoji. Digits, ©, ™ and the like stay text.
pub fn twemoji(g: &str) -> Option<&'static [u8]> {
    use twemoji_assets::png::PngTwemojiAsset;
    let pictographic = g.chars().any(|c| c as u32 >= 0x1F000 || c == '\u{FE0F}' || ('\u{2300}'..='\u{2BFF}').contains(&c));
    if !pictographic { return None; }
    let asset = PngTwemojiAsset::from_emoji(g).or_else(|| PngTwemojiAsset::from_emoji(&g.replace('\u{FE0F}', "")))?;
    Some(**asset)
}

/// Splits plain text into text runs and Unicode emoji.
fn push_text<'a>(out: &mut Vec<Seg<'a>>, t: &'a str) {
    use unicode_segmentation::UnicodeSegmentation;
    let mut start = 0;
    for (i, g) in t.grapheme_indices(true) { // keeps 👨‍👩‍👧, flags and skin tones as one emoji
        if twemoji(g).is_some() {
            if start < i { out.push(Seg::Text(&t[start..i])); }
            out.push(Seg::Unicode(g));
            start = i + g.len();
        }
    }
    if start < t.len() { out.push(Seg::Text(&t[start..])); }
}

/// Splits text into plain runs, custom emoji codes (`<:name:id>`, `<a:name:id>`), FakeNitro emoji links, and Unicode emoji.
pub fn segments(text: &str) -> Vec<Seg<'_>> {
    fn match_at(s: &str) -> Option<(usize, Seg<'_>)> {
        match s.as_bytes()[0] {
            b'<' => custom_emoji_at(s).map(|(len, name, id, anim)| (len, Seg::Emoji { name, url: emoji_url(id, anim) })),
            b'[' => {
                let mid = s.find("](")?;
                if s[1..mid].contains(['\n', ']']) { return None; }
                let rest = &s[mid + 2..];
                let end = rest.find(')')?;
                let url = &rest[..end];
                if url.chars().any(char::is_whitespace) { return None; }
                let (name, render) = fake_emoji_url(url)?;
                Some((mid + 2 + end + 1, Seg::Emoji { name, url: render }))
            }
            b'h' => {
                let mut end = s.find(|c: char| c.is_whitespace() || matches!(c, ')' | '>' | ']')).unwrap_or(s.len());
                while end > 0 && matches!(s.as_bytes()[end - 1], b'!' | b'.' | b',' | b';' | b':') { end -= 1; }
                let (name, render) = fake_emoji_url(&s[..end])?;
                Some((end, Seg::Emoji { name, url: render }))
            }
            _ => None,
        }
    }
    let (mut out, mut pending, mut i) = (Vec::new(), 0, 0);
    while i < text.len() {
        let rest = &text[i..];
        let next = [rest.find('<'), rest.find('['), rest.find("https://")].into_iter().flatten().min();
        let Some(off) = next else { break };
        let at = i + off;
        match match_at(&text[at..]) {
            Some((len, seg)) => {
                if pending < at { push_text(&mut out, &text[pending..at]); }
                out.push(seg);
                (i, pending) = (at + len, at + len);
            }
            None => i = at + 1,
        }
    }
    if pending < text.len() { push_text(&mut out, &text[pending..]); }
    out
}

fn parse_guild(v: &Value) -> Option<Guild> {
    let name = v["name"].as_str().or(v["properties"]["name"].as_str())?; // unavailable guilds have no name
    let all = v["channels"].as_array().map_or(&[][..], Vec::as_slice);
    let categories: HashMap<String, (i64, String)> = all.iter().filter(|c| c["type"].as_u64() == Some(4))
        .map(|c| (s(&c["id"]), (c["position"].as_i64().unwrap_or(0), s(&c["name"])))).collect();
    let mut chans: Vec<&Value> = all.iter()
        .filter(|c| matches!(c["type"].as_u64(), Some(0 | 2 | 5))) // text, voice, announcement
        .collect();
    // shortcut: ignores permission overwrites; hidden channels show and 403 on open.
    // Discord's order: channels outside categories first, then by category; in each, text before voice, then position
    let cat = |c: &Value| c["parent_id"].as_str().and_then(|p| categories.get(p));
    chans.sort_by_key(|c| (cat(c).map_or(i64::MIN, |k| k.0), cat(c).map(|_| s(&c["parent_id"])).unwrap_or_default(), c["type"].as_u64() == Some(2), c["position"].as_i64(), s(&c["id"])));
    let channels = chans.iter().map(|c| {
        let voice = c["type"].as_u64() == Some(2);
        Channel { id: s(&c["id"]), name: format!("{} {}", if voice { "🔊" } else { "#" }, s(&c["name"])), icon: String::new(), user_id: String::new(),
            voice, members: Vec::new(), owner: String::new(), category: cat(c).map_or(String::new(), |k| k.1.clone()) }
    }).collect();
    let emojis = v["emojis"].as_array().into_iter().flatten().filter(|e| e["available"].as_bool() != Some(false)).map(|e| {
        let (name, id, animated) = (s(&e["name"]), s(&e["id"]), e["animated"].as_bool() == Some(true));
        Emoji { code: format!("<{}:{name}:{id}>", if animated { "a" } else { "" }), url: emoji_url(&id, animated), id, name, animated }
    }).collect();
    let stickers = v["stickers"].as_array().into_iter().flatten().filter(|st| st["available"].as_bool() != Some(false)).filter_map(|st| {
        let (id, name) = (s(&st["id"]), s(&st["name"]));
        let url = sticker_url(&id, st["format_type"].as_u64().unwrap_or(1))?;
        let link = format!("{url}&name={name}");
        Some(Sticker { id, name, url, link })
    }).collect();
    let icon = v["icon"].as_str().or(v["properties"]["icon"].as_str())
        .map_or(String::new(), |h| format!("https://cdn.discordapp.com/icons/{}/{h}.png?size=96", s(&v["id"])));
    let roles = v["roles"].as_array().into_iter().flatten()
        .map(|r| (s(&r["id"]), (s(&r["name"]), r["color"].as_u64().filter(|&c| c != 0).map(|c| c as u32)))).collect();
    let owner = v["owner_id"].as_str().or(v["properties"]["owner_id"].as_str()).unwrap_or_default().to_owned();
    Some(Guild { id: s(&v["id"]), name: name.to_owned(), icon, channels, emojis, stickers, roles, owner })
}

fn parse_dms(d: &Value) -> Guild {
    let mut dms: Vec<&Value> = d["private_channels"].as_array().into_iter().flatten().collect();
    let last = |c: &Value| c["last_message_id"].as_str().and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
    dms.sort_by_key(|c| std::cmp::Reverse(last(c)));
    let channels = dms.iter().map(|c| {
        let mut name = s(&c["name"]);
        if name.is_empty() {
            let users: Vec<String> = c["recipients"].as_array().into_iter().flatten().map(user_name).collect();
            name = if users.is_empty() { "DM".into() } else { users.join(", ") };
        }
        let people: Vec<&Value> = c["recipients"].as_array().into_iter().flatten().collect();
        let (icon, user_id) = match (c["icon"].as_str(), people.as_slice()) {
            (Some(h), _) => (format!("https://cdn.discordapp.com/channel-icons/{}/{h}.png?size=64", s(&c["id"])), String::new()), // group icon
            (None, [one]) => (avatar_url(one), s(&one["id"])), // 1:1 DM: their picture and status
            _ => (String::new(), String::new()), // group without an icon: initials
        };
        let members = if c["type"].as_u64() == Some(3) { people.iter().map(|u| s(&u["id"])).collect() } else { Vec::new() };
        Channel { id: s(&c["id"]), name, icon, user_id, voice: false, members, owner: s(&c["owner_id"]), category: String::new() }
    }).collect();
    Guild { id: "@me".into(), name: "Direct Messages".into(), icon: String::new(), channels, emojis: Vec::new(), stickers: Vec::new(), roles: HashMap::new(), owner: String::new() }
}

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct VoiceFlags {
    pub muted: bool,
    pub deaf: bool,
    pub streaming: bool, // Go Live
    pub video: bool,     // camera on
}

/// Who's in a server's voice channels (from READY / GUILD_CREATE), plus their names when the member is included.
fn guild_voice(g: &Value, send: &impl Fn(Ev)) {
    let states = g["voice_states"].as_array().into_iter().flatten();
    let people: Vec<(String, String, String, String)> = states.clone().filter(|v| v["member"]["user"].is_object())
        .map(|v| { let u = &v["member"]["user"]; (s(&u["id"]), user_name(u), s(&u["username"]), avatar_url(u)) }).collect();
    if !people.is_empty() { send(Ev::Users(people)); }
    for v in states { send(voice_state(v)); }
}

/// Go Live stream keys: `guild:<guild>:<channel>:<user>`, or `call:<channel>:<user>` in DMs.
pub fn stream_key(guild: Option<&str>, channel: &str, user: &str) -> String {
    match guild { Some(g) => format!("guild:{g}:{channel}:{user}"), None => format!("call:{channel}:{user}") }
}

/// Gateway op 18: start a Go Live stream in the call we're in; op 22 unpauses it.
pub fn stream_create_cmds(guild: Option<&str>, channel: &str, key: &str) -> [String; 2] {
    [json!({"op": 18, "d": {"type": if guild.is_some() { "guild" } else { "call" }, "guild_id": guild, "channel_id": channel, "preferred_region": null}}).to_string(),
     json!({"op": 22, "d": {"stream_key": key, "paused": false}}).to_string()]
}

/// One row of a server's member list as Discord sends it: a group's header (a role shown apart, Online, Offline) or a member.
#[derive(Clone, Debug, PartialEq)]
pub enum ListItem {
    Group { id: String, count: u64 },
    Member { id: String, name: String, username: String, avatar: String, status: String },
}

/// A change to a member list, at positions counted from the top of the whole list.
#[derive(Debug, PartialEq)]
pub enum ListOp {
    Sync(usize, Vec<ListItem>), // the rows from here on, as they are now
    Insert(usize, ListItem),
    Update(usize, ListItem),
    Delete(usize),
}

fn list_item(v: &Value) -> Option<ListItem> {
    if let Some(g) = v.get("group") { return Some(ListItem::Group { id: s(&g["id"]), count: g["count"].as_u64().unwrap_or(0) }); }
    let m = v.get("member")?;
    let u = &m["user"];
    Some(ListItem::Member { id: s(&u["id"]), name: m["nick"].as_str().map_or_else(|| user_name(u), str::to_owned), username: s(&u["username"]), avatar: avatar_url(u),
        status: m["presence"]["status"].as_str().unwrap_or("offline").to_owned() })
}

/// GUILD_MEMBER_LIST_UPDATE's operations, as ListOps (INVALIDATE, Discord dropping rows we no longer subscribe to, is left out).
fn list_ops(d: &Value) -> Vec<ListOp> {
    d["ops"].as_array().into_iter().flatten().filter_map(|op| {
        let at = op["index"].as_u64().map(|i| i as usize);
        match op["op"].as_str()? {
            "SYNC" => Some(ListOp::Sync(op["range"][0].as_u64()? as usize, op["items"].as_array()?.iter().filter_map(list_item).collect())),
            "INSERT" => Some(ListOp::Insert(at?, list_item(&op["item"])?)),
            "UPDATE" => Some(ListOp::Update(at?, list_item(&op["item"])?)),
            "DELETE" => Some(ListOp::Delete(at?)),
            _ => None,
        }
    }).collect()
}

/// Applies member-list changes to our copy of it.
pub fn apply_list_ops(list: &mut Vec<ListItem>, ops: Vec<ListOp>) {
    for op in ops {
        match op {
            ListOp::Sync(start, items) => {
                if list.len() < start + items.len() { list.resize(start + items.len(), ListItem::Group { id: String::new(), count: 0 }); }
                list.splice(start..start + items.len(), items);
            }
            ListOp::Insert(i, item) => list.insert(i.min(list.len()), item),
            ListOp::Update(i, item) => if let Some(slot) = list.get_mut(i) { *slot = item },
            ListOp::Delete(i) => if i < list.len() { list.remove(i); },
        }
    }
}

/// Op 37: watch the member list `channel` shows (its permissions decide who's in it), its first 300 rows, as Discord's
/// client does when a server channel opens; the rows arrive as GUILD_MEMBER_LIST_UPDATE.
// shortcut: only the first 300 rows (groups and members); ask for further ranges on scrolling if big servers need them.
pub fn member_list_cmd(guild: &str, channel: &str) -> String {
    json!({"op": 37, "d": {"subscriptions": {guild: {"typing": true, "activities": true, "threads": true,
        "channels": {channel: [[0, 99], [100, 199], [200, 299]]}}}}}).to_string()
}

/// Op 13: "is there a call in this DM?"; answered with CALL_CREATE if there is.
pub fn call_connect_cmd(channel: &str) -> String { json!({"op": 13, "d": {"channel_id": channel}}).to_string() }

/// Op 20: watch someone's stream. Op 19: stop streaming or watching.
pub fn stream_watch_cmd(key: &str) -> String { json!({"op": 20, "d": {"stream_key": key}}).to_string() }
pub fn stream_delete_cmd(key: &str) -> String { json!({"op": 19, "d": {"stream_key": key}}).to_string() }

fn voice_state(d: &Value) -> Ev {
    let on = |k: &str| d[k].as_bool() == Some(true);
    Ev::VoiceState { user_id: s(&d["user_id"]), guild_id: d["guild_id"].as_str().map(str::to_owned), channel_id: d["channel_id"].as_str().map(str::to_owned), session_id: s(&d["session_id"]),
        flags: VoiceFlags { muted: on("self_mute") || on("mute"), deaf: on("self_deaf") || on("deaf"), streaming: on("self_stream"), video: on("self_video") } }
}

/// Everyone READY tells us about by name: DM recipients and the `users` list.
fn ready_users(d: &Value) -> Vec<(String, String, String, String)> {
    let dm_people = d["private_channels"].as_array().into_iter().flatten().flat_map(|c| c["recipients"].as_array().into_iter().flatten());
    let related = d["relationships"].as_array().into_iter().flatten().map(|r| &r["user"]).filter(|u| u.is_object()); // older READYs carry them here
    let guild_members = d["guilds"].as_array().into_iter().flatten()
        .flat_map(|g| g["members"].as_array().into_iter().flatten())
        .map(|m| &m["user"]).filter(|u| u.is_object());
    let me = std::iter::once(&d["user"]).filter(|u| u.is_object());
    d["users"].as_array().into_iter().flatten().chain(dm_people).chain(related).chain(guild_members).chain(me)
        .map(|u| (s(&u["id"]), user_name(u), s(&u["username"]), avatar_url(u))).collect()
}

/// Relationship types, as Discord numbers them.
pub const FRIEND: u8 = 1;
pub const BLOCKED: u8 = 2;
pub const INCOMING: u8 = 3; // a request to us
pub const OUTGOING: u8 = 4; // our request, not answered yet

/// (user id, type) for everyone READY lists as a friend, blocked, or with a request either way.
fn ready_relationships(d: &Value) -> Vec<(String, u8)> {
    d["relationships"].as_array().into_iter().flatten()
        .filter_map(|r| Some((r["id"].as_str().or(r["user_id"].as_str())?.to_owned(), r["type"].as_u64()? as u8))).collect()
}

/// (user id, status) from a presence object; READY's merged lists use `user_id` instead of `user.id`.
fn presence(p: &Value) -> Option<(String, Presence)> {
    let id = p["user"]["id"].as_str().or(p["user_id"].as_str())?;
    let platforms = p["client_status"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
    Some((id.to_owned(), Presence { status: p["status"].as_str().unwrap_or("offline").to_owned(), platforms, activity: activity(&p["activities"]) }))
}

/// What someone is up to, Discord-style: their custom status, else "Playing Rocket League" and so on.
fn activity(list: &Value) -> String {
    let acts: Vec<&Value> = list.as_array().into_iter().flatten().collect();
    if let Some(c) = acts.iter().find(|a| a["type"].as_u64() == Some(4)) {
        let text = s(&c["state"]).replace(char::is_control, " "); // one line in lists
        let emoji = c["emoji"]["id"].is_null().then(|| s(&c["emoji"]["name"])).unwrap_or_default(); // Unicode emoji only
        let custom = format!("{emoji} {text}").trim().to_owned();
        if !custom.is_empty() { return custom; }
    }
    acts.iter().find(|a| a["type"].as_u64() != Some(4)).map_or(String::new(), |a| {
        let name = s(&a["name"]);
        match a["type"].as_u64() { Some(1) => format!("Streaming {name}"), Some(2) => format!("Listening to {name}"),
            Some(3) => format!("Watching {name}"), Some(5) => format!("Competing in {name}"), _ => format!("Playing {name}") }
    })
}

/// Friends' and server members' statuses as READY lists them (older and newer layouts both).
// shortcut: big servers only send presences for members Discord deems relevant; others show no dot.
fn ready_presences(d: &Value) -> Vec<(String, Presence)> {
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let mut all = list(&d["presences"]);
    all.extend(list(&d["merged_presences"]["friends"]));
    for g in list(&d["merged_presences"]["guilds"]).iter().chain(list(&d["guilds"]).iter().map(|g| &g["presences"])) {
        all.extend(list(g));
    }
    all.iter().filter_map(presence).collect()
}

/// Runs forever on its own thread, reconnecting on errors. Stops only on auth failure.
/// `cmds`: raw gateway payloads to send (voice state updates for calls).
/// What READY says about us, our servers and DMs, as UI events.
fn ready_events(d: &Value) -> [Ev; 3] {
    let mut guilds = vec![parse_dms(d)];
    guilds.extend(d["guilds"].as_array().into_iter().flatten().filter_map(parse_guild));
    let status = d["user_settings"]["status"].as_str().or(d["sessions"][0]["status"].as_str()).unwrap_or("online").to_owned();
    [Ev::Ready { me: user_name(&d["user"]), me_id: s(&d["user"]["id"]), avatar: avatar_url(&d["user"]), status,
        nitro: d["user"]["premium_type"].as_u64().unwrap_or(0) > 0, guilds, presences: ready_presences(d), live: true },
     Ev::Users(ready_users(d)), Ev::Relationships(ready_relationships(d))]
}

/// `cache`: where the last READY is kept. It's shown straight away (Discord takes a second or two to
/// send a fresh one) and replaced when that arrives; voice states aren't replayed, they'd be stale.
/// `presence`: the status picked in Dancord as its `presence_cmd`, or empty; sessions start with it, so Invisible never shows as online.
pub fn run_gateway(token: String, tx: Sender<Ev>, ctx: Context, cmds: std::sync::mpsc::Receiver<String>, cache: Option<std::path::PathBuf>, presence: std::sync::Arc<std::sync::Mutex<String>>) {
    if let Some(d) = cache.as_ref().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
        for mut ev in ready_events(&d) {
            // statuses from then may be days old (everyone online back then would stay so): the live READY brings them
            if let Ev::Ready { presences, live, .. } = &mut ev { presences.clear(); *live = false; }
            let _ = tx.send(ev);
        }
        ctx.request_repaint();
    }
    let cache = cache.as_deref();
    let (mut resume, mut tries) = (None, 0u32);
    let mut pending = Vec::new(); // commands not sent yet: a leave or mute clicked while offline goes out on reconnect
    loop {
        let mut up = false; // READY or RESUMED came: the connection worked, so the next one starts quickly again
        match session(&token, &tx, &ctx, &cmds, cache, &mut resume, &mut up, &mut pending, &presence) {
            Ok(()) => return,
            Err(e) => { let _ = tx.send(Ev::Status(format!("Disconnected ({e}), reconnecting…"))); ctx.request_repaint(); }
        }
        tries = if up { 1 } else { tries + 1 };
        // back quickly (a call outlives only a short gap), slower while it keeps failing (offline): 1, 2, 4 … 30 s
        let until = Instant::now() + Duration::from_secs((1u64 << (tries - 1).min(5)).min(30));
        loop {
            match cmds.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(cmd) => pending.push(cmd),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

/// Moves the app's waiting commands into `pending`, in order; true once the app has logged out or quit (its last
/// commands, such as leaving the call, are still in `pending` to send).
fn take_cmds(cmds: &std::sync::mpsc::Receiver<String>, pending: &mut Vec<String>) -> bool {
    loop {
        match cmds.try_recv() {
            Ok(cmd) => pending.push(cmd),
            Err(std::sync::mpsc::TryRecvError::Empty) => return false,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => return true,
        }
    }
}

/// What it takes to pick a gateway session up again after the connection drops (op 6, RESUME) instead of starting a
/// new one: Discord ends a call when its session ends, so logging in afresh after every hiccup (or every time Discord
/// asks clients to reconnect) cut calls off. `seq`: the last event we got, so Discord replays only what we missed.
struct Resume { session_id: String, url: String, seq: Value }

/// Where to connect: a resumable session's own server (from READY), with the usual options; else the main gateway.
fn gateway_url(resume: Option<&Resume>) -> String {
    match resume.filter(|r| r.url.starts_with("wss://")) {
        Some(r) => format!("{}/{}", r.url.trim_end_matches('/'), &GATEWAY[GATEWAY.find('?').unwrap_or(GATEWAY.len())..]),
        None => GATEWAY.to_owned(),
    }
}

/// One gateway connection, until it drops (Err) or the app logs out (Ok). Resumes `resume`'s session if there is one,
/// else identifies; keeps `resume` up to date, and empties it when Discord says the session can't be resumed.
fn session(token: &str, tx: &Sender<Ev>, ctx: &Context, cmds: &std::sync::mpsc::Receiver<String>, cache: Option<&std::path::Path>,
    resume: &mut Option<Resume>, up: &mut bool, pending: &mut Vec<String>, our_presence: &std::sync::Mutex<String>) -> Result<(), Box<dyn std::error::Error>> {
    let send = |ev| { let _ = tx.send(ev); ctx.request_repaint(); };
    // busy servers send these all the time, mostly about people not on screen: one redraw for many
    let send_soon = |ev| { let _ = tx.send(ev); ctx.request_repaint_after(Duration::from_millis(250)); };
    // READY lists every guild and can exceed tungstenite's 16 MiB frame default on big accounts.
    let limits = tungstenite::protocol::WebSocketConfig::default()
        .max_frame_size(Some(256 << 20)).max_message_size(Some(256 << 20));
    let url = gateway_url(resume.as_ref());
    let (mut ws, _) = tungstenite::client::connect_with_config(url.as_str(), Some(limits), 3)?;
    let mut z = flate2::write::ZlibDecoder::new(Vec::new()); // one inflater for the whole connection
    let hello: Value = serde_json::from_str(&inflate(&mut z, &ws.read()?.into_data())?.ok_or("HELLO split across messages")?)?;
    let interval = Duration::from_millis(hello["d"]["heartbeat_interval"].as_u64().unwrap_or(41_250));
    set_read_timeout(&mut ws)?;
    let mut seq = Value::Null;
    match resume.as_ref() {
        Some(r) => {
            seq = r.seq.clone();
            ws.send(Message::text(json!({"op": 6, "d": {"token": token, "session_id": r.session_id, "seq": r.seq}}).to_string()))?;
            send(Ev::Status("Reconnecting…".into()));
        }
        None => {
            let mut identify = json!({"op": 2, "d": {"token": token, "intents": INTENTS,
                "properties": {"os": std::env::consts::OS, "browser": "dancord", "device": "dancord"}}});
            if let Ok(v) = serde_json::from_str::<Value>(&our_presence.lock().unwrap()) { identify["d"]["presence"] = v["d"].clone(); }
            ws.send(Message::text(identify.to_string()))?;
            send(Ev::Status("Connecting…".into()));
        }
    }

    let mut next_beat = Instant::now() + interval;
    let mut acked = true; // the last heartbeat was answered (op 11)
    loop {
        if Instant::now() >= next_beat {
            // no answer to the last one: the connection is dead without having said so; resume on a fresh one
            if !acked { let _ = ws.close(None); return Err("no reply to the heartbeat".into()); }
            ws.send(Message::text(json!({"op": 1, "d": seq}).to_string()))?;
            (next_beat, acked) = (Instant::now() + interval, false);
        }
        let gone = take_cmds(cmds, pending);
        while resume.is_some() && let Some(cmd) = pending.first() { // not before a new session is READY; each leaves `pending` only once sent: a dropped connection keeps the rest
            ws.send(Message::text(cmd.clone()))?;
            pending.remove(0);
        }
        if gone { let _ = ws.close(None); let _ = ws.flush(); return Ok(()); } // the app logged out or quit
        let text = match ws.read() {
            Ok(Message::Binary(b)) => match inflate(&mut z, &b)? { Some(t) => t, None => continue }, // rest of the payload to come
            Ok(Message::Text(t)) => t.to_string(),
            Ok(Message::Close(f)) => {
                let code = f.as_ref().map_or(0, |f| u16::from(f.code));
                if code == 4004 {
                    send(Ev::AuthFailed);
                    return Ok(());
                }
                // these mean the session can't be picked up again (bad sequence, timed out, or settings it refused)
                if matches!(code, 4007 | 4009 | 4010..=4014) { *resume = None; }
                return Err(format!("closed: {f:?}").into());
            }
            Ok(_) => continue,
            Err(e) if is_timeout(&e) => continue,
            Err(e) => return Err(e.into()),
        };
        let v: Value = serde_json::from_str(&text)?;
        if !v["s"].is_null() {
            seq = v["s"].clone();
            if let Some(r) = resume.as_mut() { r.seq = seq.clone(); }
        }
        match v["op"].as_u64() {
            Some(0) => {
                let d = &v["d"];
                match v["t"].as_str() {
                    Some("RESUMED") => { // the same session again: calls carry on, and what we missed has been replayed
                        *up = true;
                        send(Ev::Log("gateway: resumed".into()));
                        send(Ev::Status(String::new()));
                    }
                    Some("READY") => {
                        *up = true;
                        *resume = Some(Resume { session_id: s(&d["session_id"]), url: s(&d["resume_gateway_url"]), seq: seq.clone() });
                        // Discord only tells us about running DM calls when asked (op 13, as its own client does per DM)
                        let evs = ready_events(d);
                        if let Ev::Ready { guilds, .. } = &evs[0] {
                            for c in guilds[0].channels.iter().take(20) { ws.send(Message::text(call_connect_cmd(&c.id)))?; }
                        }
                        // a failed send means the app logged out meanwhile: don't write its account back to disk
                        if !evs.into_iter().all(|ev| tx.send(ev).is_ok()) { return Ok(()); }
                        ctx.request_repaint();
                        for g in d["guilds"].as_array().into_iter().flatten() { guild_voice(g, &send); }
                        if let Some(p) = cache { let _ = std::fs::write(p, d.to_string()); } // shown at the next launch while this one loads
                    }
                    Some("GUILD_CREATE") => {
                        for p in d["presences"].as_array().into_iter().flatten().filter_map(presence) { send(Ev::Presence(p.0, p.1)); }
                        guild_voice(d, &send);
                        if let Some(g) = parse_guild(d) { send(Ev::Guild(g)) }
                    }
                    Some("GUILD_UPDATE") => if let Some(g) = parse_guild(d) { send(Ev::GuildUpdate(g)) },
                    // a server only down for a while also sends this, with "unavailable": it comes back with GUILD_CREATE
                    Some("GUILD_DELETE") => if d["unavailable"].as_bool() != Some(true) { send(Ev::GuildGone(s(&d["id"]))) },
                    Some(t @ ("CHANNEL_CREATE" | "CHANNEL_UPDATE" | "CHANNEL_DELETE")) => channel_event(t, d, &send),
                    Some("PRESENCE_UPDATE") => if let Some((id, st)) = presence(d) { send_soon(Ev::Presence(id, st)) },
                    Some("VOICE_STATE_UPDATE") => send(voice_state(d)),
                    Some("VOICE_SERVER_UPDATE") => send(Ev::VoiceServer {
                        token: s(&d["token"]), endpoint: s(&d["endpoint"]),
                        server_id: d["guild_id"].as_str().or(d["channel_id"].as_str()).unwrap_or_default().to_owned(), // DMs: the channel
                    }),
                    Some("CALL_CREATE" | "CALL_UPDATE") => {
                        for vs in d["voice_states"].as_array().into_iter().flatten() { send(voice_state(vs)); }
                        let ringing = d["ringing"].as_array().into_iter().flatten().filter_map(|r| r.as_str().map(str::to_owned)).collect();
                        send(Ev::Call { channel_id: s(&d["channel_id"]), ringing });
                    }
                    Some("CALL_DELETE") => send(Ev::CallEnd(s(&d["channel_id"]))),
                    Some("STREAM_CREATE") => send(Ev::StreamCreate { key: s(&d["stream_key"]), rtc_server_id: s(&d["rtc_server_id"]) }),
                    Some("STREAM_SERVER_UPDATE") => send(Ev::StreamServer { key: s(&d["stream_key"]), endpoint: s(&d["endpoint"]), token: s(&d["token"]) }),
                    Some("STREAM_DELETE") => send(Ev::StreamDelete(s(&d["stream_key"]))),
                    Some("MESSAGE_CREATE") => send(Ev::Message(parse_msg(d))),
                    Some("MESSAGE_UPDATE") => send(Ev::Edit(d.clone())),
                    Some("MESSAGE_DELETE") => send(Ev::Delete { channel_id: s(&d["channel_id"]), id: s(&d["id"]) }),
                    Some("MESSAGE_DELETE_BULK") => for id in d["ids"].as_array().into_iter().flatten() {
                        send(Ev::Delete { channel_id: s(&d["channel_id"]), id: s(id) });
                    },
                    Some("TYPING_START") => send_soon(Ev::Typing { channel_id: s(&d["channel_id"]), user_id: s(&d["user_id"]) }),
                    Some("RELATIONSHIP_ADD" | "RELATIONSHIP_UPDATE") => {
                        let u = &d["user"];
                        if u.is_object() { send(Ev::Users(vec![(s(&u["id"]), user_name(u), s(&u["username"]), avatar_url(u))])); }
                        if let Some(t) = d["type"].as_u64() { send(Ev::Relationship { id: s(&d["id"]), kind: Some(t as u8) }); }
                    }
                    Some("RELATIONSHIP_REMOVE") => send(Ev::Relationship { id: s(&d["id"]), kind: None }),
                    Some("GUILD_MEMBER_LIST_UPDATE") => send(Ev::MemberList { guild_id: s(&d["guild_id"]), ops: list_ops(d),
                        counts: (d["online_count"].as_u64().unwrap_or(0), d["member_count"].as_u64().unwrap_or(0)) }),
                    Some(t @ ("MESSAGE_REACTION_ADD" | "MESSAGE_REACTION_REMOVE")) => send(Ev::React {
                        channel_id: s(&d["channel_id"]), message_id: s(&d["message_id"]), user_id: s(&d["user_id"]),
                        reaction: reaction_of(&d["emoji"]), add: t == "MESSAGE_REACTION_ADD" }),
                    _ => {}
                }
            }
            Some(1) => ws.send(Message::text(json!({"op": 1, "d": seq}).to_string()))?, // Discord asks for one now
            Some(11) => acked = true,
            Some(7) => return Err("server asked to reconnect".into()), // routine: resume on a fresh connection
            Some(9) => { // invalid session: `d` says whether it can still be resumed
                if v["d"].as_bool() != Some(true) { *resume = None; }
                return Err("session no longer valid".into());
            }
            _ => {}
        }
    }
}

/// zlib-stream: Discord ends every payload with a sync flush (00 00 FF FF). A payload can span several
/// websocket messages, so until that suffix arrives the output is kept and None returned.
fn inflate(z: &mut flate2::write::ZlibDecoder<Vec<u8>>, data: &[u8]) -> std::io::Result<Option<String>> {
    use std::io::Write;
    z.write_all(data)?;
    if !data.ends_with(&[0, 0, 0xff, 0xff]) { return Ok(None); }
    z.flush()?;
    String::from_utf8(std::mem::take(z.get_mut())).map(Some).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn channel_event(t: &str, d: &Value, send: &impl Fn(Ev)) {
    if t == "CHANNEL_DELETE" {
        send(Ev::ChannelDelete { guild_id: d["guild_id"].as_str().map(str::to_owned), id: s(&d["id"]) });
    } else if d["guild_id"].is_null() && matches!(d["type"].as_u64(), Some(1 | 3)) {
        let people: Vec<_> = d["recipients"].as_array().into_iter().flatten()
            .map(|u| (s(&u["id"]), user_name(u), s(&u["username"]), avatar_url(u))).collect();
        if !people.is_empty() { send(Ev::Users(people)); }
        if let Some(channel) = parse_dms(&json!({"private_channels": [d]})).channels.into_iter().next() {
            send(Ev::ChannelUpsert { guild_id: None, channel });
        }
    } else if let Some(gid) = d["guild_id"].as_str() && matches!(d["type"].as_u64(), Some(0 | 2 | 5)) {
        let voice = d["type"].as_u64() == Some(2);
        let channel = Channel { id: s(&d["id"]), name: format!("{} {}", if voice { "🔊" } else { "#" }, s(&d["name"])),
            icon: String::new(), user_id: String::new(), voice, members: Vec::new(), owner: String::new(), category: String::new() };
        send(Ev::ChannelUpsert { guild_id: Some(gid.to_owned()), channel });
    }
}

/// The one client for Discord and its pictures: it keeps connections open between requests (each new one costs several round trips).
pub fn http() -> &'static ureq::Agent {
    static AGENT: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(||
        ureq::Agent::config_builder().max_idle_connections(24).max_idle_connections_per_host(8).max_idle_age(Duration::from_secs(60)).build().new_agent());
    &AGENT
}

fn get(token: &str, path: &str) -> Result<Value, ureq::Error> {
    http().get(format!("{API}{path}")).header("Authorization", token).call()?.body_mut().read_json()
}

/// The invite codes in `text`, in order and once each: discord.gg/CODE and discord(app).com/invite/CODE links (with or
/// without https://, ptb./canary. too).
pub fn invite_codes(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in text.split(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '(' | ')' | '"' | '\'')) {
        let w = word.trim_start_matches("https://").trim_start_matches("http://").trim_start_matches("www.");
        let w = w.trim_start_matches("ptb.").trim_start_matches("canary.");
        let rest = ["discord.gg/", "discord.com/invite/", "discordapp.com/invite/"].iter().find_map(|p| w.strip_prefix(p));
        let Some(code) = rest.map(|r| r.split(['?', '#', '/']).next().unwrap_or_default()) else { continue };
        let ok = (2..=32).contains(&code.len()) && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if ok && !out.iter().any(|c| c == code) { out.push(code.to_owned()); }
    }
    out
}

/// What an invite leads to, for its card: a server (or a group DM), its picture, and how many are in it.
#[derive(Clone)]
pub struct Invite {
    pub guild_id: String, // empty for a group DM's invite
    pub name: String,
    pub icon: String,     // CDN URL; empty: initials
    pub online: u64,
    pub members: u64,
}

fn parse_invite(v: &Value) -> Option<Invite> {
    let (g, c) = (&v["guild"], &v["channel"]);
    let name = g["name"].as_str().or(c["name"].as_str()).map(str::to_owned)
        .or_else(|| c["recipients"].as_array().map(|r| r.iter().map(user_name).collect::<Vec<_>>().join(", ")))?;
    let icon = match (g["icon"].as_str(), c["icon"].as_str()) {
        (Some(h), _) => format!("https://cdn.discordapp.com/icons/{}/{h}.png?size=96", s(&g["id"])),
        (None, Some(h)) => format!("https://cdn.discordapp.com/channel-icons/{}/{h}.png?size=96", s(&c["id"])),
        _ => String::new(),
    };
    Some(Invite { guild_id: s(&g["id"]), name, icon, online: v["approximate_presence_count"].as_u64().unwrap_or(0),
        members: v["approximate_member_count"].as_u64().unwrap_or(0) })
}

/// Looks an invite up (with member counts): Ev::Invite with what it leads to, or why it can't be used.
pub fn fetch_invite(token: String, code: String, tx: Sender<Ev>, ctx: Context) {
    std::thread::spawn(move || {
        let got = match http().get(format!("{API}/invites/{code}?with_counts=true")).header("Authorization", &token)
            .config().http_status_as_error(false).build().call() {
            Ok(mut r) => {
                let v: Value = r.body_mut().read_json().unwrap_or_default();
                parse_invite(&v).ok_or_else(|| if v["code"].as_u64() == Some(10006) { "Invalid or expired invite".to_owned() }
                    else { v["message"].as_str().unwrap_or("Couldn't load the invite").to_owned() })
            }
            Err(e) => Err(format!("Couldn't load the invite: {e}")),
        };
        let _ = tx.send(Ev::Invite(code, got));
        ctx.request_repaint();
    });
}

pub fn fetch_history(token: String, channel: String, tx: Sender<Ev>, ctx: Context) {
    std::thread::spawn(move || {
        let ev = match get(&token, &format!("/channels/{channel}/messages?limit=50")) {
            Ok(v) => Ev::History(channel, Ok(v.as_array().into_iter().flatten().rev().map(parse_msg).collect())),
            Err(e) => Ev::History(channel, Err(format!("Couldn't load messages: {e}"))),
        };
        let _ = tx.send(ev);
        ctx.request_repaint();
    });
}

/// What a message answers: the other message's id, and whether its author is pinged.
pub type ReplyTo = Option<(String, bool)>;

/// Adds the reply to a message about to be sent, and turns a leading "@silent" into Discord's no-notification flag.
fn message_body(mut body: Value, reply_to: ReplyTo) -> Value {
    if let Some((id, ping)) = reply_to {
        body["message_reference"] = json!({"message_id": id});
        if !ping { body["allowed_mentions"] = json!({"parse": ["users", "roles", "everyone"], "replied_user": false}); }
    }
    let rest = body["content"].as_str().and_then(|c| c.strip_prefix("@silent")).filter(|r| r.is_empty() || r.starts_with(char::is_whitespace)).map(|r| r.trim_start().to_owned());
    if let Some(rest) = rest.filter(|r| !r.is_empty() || body["attachments"].is_array()) { // alone it's only text
        (body["content"], body["flags"]) = (json!(rest), json!(1 << 12));
    }
    body
}

/// The sent message comes back through the gateway as MESSAGE_CREATE, so nothing is added locally.
pub fn send_message(token: String, channel: String, content: String, reply_to: ReplyTo, tx: Sender<Ev>, ctx: Context) {
    let body = message_body(json!({"content": content}), reply_to);
    rest(token, "POST", format!("/channels/{channel}/messages"), Some(body), "Send failed", tx, ctx);
}

pub fn send_sticker(token: String, channel: String, sticker_id: String, reply_to: ReplyTo, tx: Sender<Ev>, ctx: Context) {
    let body = message_body(json!({"sticker_ids": [sticker_id]}), reply_to);
    rest(token, "POST", format!("/channels/{channel}/messages"), Some(body), "Send failed", tx, ctx);
}

/// Passes message `id` of channel `from` on to channel `to`.
pub fn forward(token: String, from: String, id: String, to: &str, tx: Sender<Ev>, ctx: Context) {
    let body = json!({"message_reference": {"type": 1, "channel_id": from, "message_id": id}});
    rest(token, "POST", format!("/channels/{to}/messages"), Some(body), "Forward failed", tx, ctx);
}

/// The messages around `id`, oldest first: for jumping to one that isn't loaded.
pub fn fetch_around(token: String, channel: String, id: String, tx: Sender<Ev>, ctx: Context) {
    std::thread::spawn(move || {
        let list = get(&token, &format!("/channels/{channel}/messages?limit=50&around={id}")).map_err(|e| format!("Couldn't load that message: {e}"))
            .map(|v| v.as_array().into_iter().flatten().rev().map(parse_msg).collect());
        let _ = tx.send(Ev::Around { channel, id, list });
        ctx.request_repaint();
    });
}

/// What's typed into the search box as Discord's search parameters. `from:name` and `has:link|image|video|file|sound|sticker`
/// narrow it, as in Discord; `user_id` finds a name's id (one it doesn't know is searched for as text).
pub fn search_params(text: &str, user_id: impl Fn(&str) -> Option<String>) -> String {
    let (mut words, mut out) = (Vec::new(), String::new());
    for w in text.split_whitespace() {
        if let Some(id) = w.strip_prefix("from:").and_then(|n| user_id(n.trim_start_matches('@'))) { out += &format!("&author_id={id}"); }
        else if let Some(h) = w.strip_prefix("has:").filter(|h| ["link", "image", "video", "file", "sound", "sticker", "embed"].contains(h)) { out += &format!("&has={h}"); }
        else { words.push(w); }
    }
    if !words.is_empty() { out += &format!("&content={}", percent(&words.join(" "))); }
    out
}

/// Searches a server, or one DM when `guild` is None, newest first from the `offset`th result. Ev::Found brings `ask` back.
pub fn search(token: String, guild: Option<&str>, channel: &str, params: &str, offset: usize, ask: u64, tx: Sender<Ev>, ctx: Context) {
    let path = format!("/{}/messages/search?offset={offset}{params}", guild.map_or(format!("channels/{channel}"), |g| format!("guilds/{g}")));
    std::thread::spawn(move || {
        let found = get(&token, &path).map_err(|e| e.to_string()).and_then(|v| parse_found(&v));
        let _ = tx.send(Ev::Found(ask, found));
        ctx.request_repaint();
    });
}

/// `{"total_results", "messages": [[message, …], …]}`: each inner list is one result, the match marked `hit`.
fn parse_found(v: &Value) -> Result<(u64, Vec<Msg>), String> {
    let list = v["messages"].as_array().ok_or("Discord is still getting these messages ready to search. Try again in a moment.")?;
    let hits = list.iter().filter_map(|group| { let g = group.as_array()?; g.iter().find(|m| m["hit"].as_bool() == Some(true)).or(g.first()) });
    Ok((v["total_results"].as_u64().unwrap_or(0), hits.map(parse_msg).collect()))
}

/// A link to a channel or message, `https://discord.com/channels/<server>/<channel>[/<message>]`: (channel, message).
pub fn message_link(url: &str) -> Option<(&str, Option<&str>)> {
    let rest = url.strip_prefix("https://")?;
    let rest = rest.strip_prefix("ptb.").or(rest.strip_prefix("canary.")).unwrap_or(rest);
    let path = rest.strip_prefix("discord.com/channels/").or(rest.strip_prefix("discordapp.com/channels/"))?;
    let mut ids = path.split('/').skip(1);
    let id = |s: &&str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    Some((ids.next().filter(id)?, ids.next().filter(id)))
}

/// Sends someone a message in our DM with them (made if it doesn't exist yet), without opening it.
pub fn send_dm(token: String, user: String, content: String, tx: Sender<Ev>, ctx: Context) {
    std::thread::spawn(move || {
        let r = http().post(format!("{API}/users/@me/channels")).header("Authorization", &token)
            .send_json(json!({"recipient_id": user})).and_then(|mut r| r.body_mut().read_json::<Value>());
        match r {
            Ok(c) => send_message(token, s(&c["id"]), content, None, tx, ctx),
            Err(e) => { let _ = tx.send(Ev::Status(format!("Couldn't send the invite: {e}"))); ctx.request_repaint(); }
        }
    });
}

/// Ev::Edited once Discord has it. If that fails the edit box is still open, text and all.
pub fn edit_message(token: String, channel: String, id: String, content: String, tx: Sender<Ev>, ctx: Context) {
    std::thread::spawn(move || {
        let r = http().patch(format!("{API}/channels/{channel}/messages/{id}")).header("Authorization", &token)
            .send_json(json!({"content": content})).and_then(|mut r| r.body_mut().read_json::<Value>());
        let _ = tx.send(match r { Ok(v) => Ev::Edited(v), Err(e) => Ev::Status(format!("Edit failed: {e}")) });
        ctx.request_repaint();
    });
}

pub fn delete_message(token: String, channel: String, id: String, tx: Sender<Ev>, ctx: Context) {
    rest(token, "DELETE", format!("/channels/{channel}/messages/{id}"), None, "Delete failed", tx, ctx);
}

/// Closes a DM, or leaves a group DM.
pub fn close_channel(token: String, channel: String, tx: Sender<Ev>, ctx: Context) {
    rest(token, "DELETE", format!("/channels/{channel}"), None, "Couldn't leave", tx, ctx);
}

/// Removes someone from a group DM we own (which also drops them from its call).
pub fn remove_recipient(token: String, channel: String, user: String, tx: Sender<Ev>, ctx: Context) {
    rest(token, "DELETE", format!("/channels/{channel}/recipients/{user}"), None, "Couldn't remove them", tx, ctx);
}

/// Leaves a server. Discord answers with GUILD_DELETE, which takes it out of the list.
pub fn leave_guild(token: String, guild: String, tx: Sender<Ev>, ctx: Context) {
    rest(token, "DELETE", format!("/users/@me/guilds/{guild}"), None, "Couldn't leave the server", tx, ctx);
}

/// Invite People: a 7-day, unlimited-use invite to `channel`, as Discord's dialog makes by default. Ev::InviteMade.
/// A group DM passes its own id as `guild`, and gets Discord's 24-hour group invite.
pub fn create_invite(token: String, guild: String, channel: String, tx: Sender<Ev>, ctx: Context) {
    std::thread::spawn(move || {
        let body = if guild == channel { json!({"max_age": 86400}) } else { json!({"max_age": 604800, "max_uses": 0, "temporary": false}) };
        let got = match http().post(format!("{API}/channels/{channel}/invites")).header("Authorization", &token)
            .config().http_status_as_error(false).build().send_json(body) {
            Ok(mut r) => {
                let ok = r.status().is_success();
                let v: Value = r.body_mut().read_json().unwrap_or_default();
                match v["code"].as_str() {
                    Some(code) if ok => Ok(format!("https://discord.gg/{code}")),
                    _ if v["code"].as_u64() == Some(50013) => Err("You don't have permission to create invites here".to_owned()),
                    _ => Err(v["message"].as_str().unwrap_or("Couldn't create an invite").to_owned()),
                }
            }
            Err(e) => Err(format!("Couldn't create an invite: {e}")),
        };
        let _ = tx.send(Ev::InviteMade(guild, got));
        ctx.request_repaint();
    });
}

/// Server Settings: renames a server (needs Manage Server).
pub fn rename_guild(token: String, guild: String, name: String, tx: Sender<Ev>, ctx: Context) {
    rest(token, "PATCH", format!("/guilds/{guild}"), Some(json!({"name": name})), "Couldn't rename the server", tx, ctx);
}

/// Our nickname in a server; empty resets it to our display name.
pub fn set_nick(token: String, guild: String, nick: String, tx: Sender<Ev>, ctx: Context) {
    rest(token, "PATCH", format!("/guilds/{guild}/members/@me"), Some(json!({"nick": nick})), "Couldn't change your nickname", tx, ctx);
}

/// Pins a message to its channel.
pub fn pin(token: String, channel: String, id: String, tx: Sender<Ev>, ctx: Context) {
    rest(token, "PUT", format!("/channels/{channel}/pins/{id}"), None, "Pin failed", tx, ctx);
}

/// The channel's pinned messages (newest first), for the pins popup.
pub fn fetch_pins(token: String, channel: String, tx: Sender<Ev>, ctx: Context) {
    std::thread::spawn(move || {
        let pins = get(&token, &format!("/channels/{channel}/messages/pins?limit=50")).map(|v| parse_pins(&v)).map_err(|e| e.to_string());
        let _ = tx.send(Ev::Pins(channel, pins));
        ctx.request_repaint();
    });
}

/// `{"items": [{"pinned_at", "message"}], "has_more"}` (current), or a bare array of messages (the older endpoint).
fn parse_pins(v: &Value) -> Vec<Msg> {
    match v["items"].as_array() {
        Some(items) => items.iter().map(|p| parse_msg(&p["message"])).collect(),
        None => v.as_array().into_iter().flatten().map(parse_msg).collect(),
    }
}

/// Adds (or with `add` false, removes) our reaction. `key`: the emoji, or name:id for custom ones.
pub fn react(token: String, channel: String, id: String, key: &str, add: bool, tx: Sender<Ev>, ctx: Context) {
    let path = format!("/channels/{channel}/messages/{id}/reactions/{}/@me", percent(key));
    rest(token, if add { "PUT" } else { "DELETE" }, path, None, "Reaction failed", tx, ctx);
}

/// Shows "… is typing" to others for ~10 s.
pub fn typing(token: String, channel: String, tx: Sender<Ev>, ctx: Context) {
    rest(token, "POST", format!("/channels/{channel}/typing"), Some(json!({})), "Typing", tx, ctx);
}

/// Uploads files (with optional text) as one message, the way Discord's own client does: each file goes
/// straight to Discord's storage first, then the message names them. (A multipart POST to /messages is
/// refused with 413 past a few MB, while this goes up to the account's own limit.)
/// An upload in progress, for the progress bar: bytes sent of `total`; `done` once it finished or failed.
pub struct Upload {
    pub channel: String,
    pub total: u64,
    pub sent: Arc<AtomicU64>,
    pub done: Arc<AtomicBool>,
    pub started: std::time::Instant,
}

/// A file being read for upload: counts what has been sent, and repaints the progress bar at most 10 times a second.
struct Counted { file: std::fs::File, sent: Arc<AtomicU64>, ctx: Context, painted: std::time::Instant }

impl std::io::Read for Counted {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.file.read(buf)?;
        self.sent.fetch_add(n as u64, Ordering::Relaxed);
        if self.painted.elapsed() > Duration::from_millis(100) { self.painted = std::time::Instant::now(); self.ctx.request_repaint(); }
        Ok(n)
    }
}

pub fn upload(token: String, channel: String, content: String, files: Vec<std::path::PathBuf>, reply_to: ReplyTo, anonymise: bool, tx: Sender<Ev>, ctx: Context) -> Upload {
    let total = files.iter().filter_map(|f| std::fs::metadata(f).ok()).map(|m| m.len()).sum();
    let up = Upload { channel: channel.clone(), total, sent: Arc::default(), done: Arc::default(), started: std::time::Instant::now() };
    let (sent, done) = (up.sent.clone(), up.done.clone());
    std::thread::spawn(move || {
        let r = (|| -> Result<(), String> {
            let name = |f: &std::path::PathBuf| f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let sent_as: Vec<String> = files.iter().map(|f| if anonymise { crate::plugins::anonymous_name(&name(f)) } else { name(f) }).collect();
            let mut sizes = Vec::new();
            for f in &files { sizes.push(std::fs::metadata(f).map_err(|e| format!("{}: {e}", name(f)))?.len()); }
            let wanted: Vec<Value> = sent_as.iter().zip(&sizes).enumerate()
                .map(|(i, (f, size))| json!({"id": i.to_string(), "filename": f, "file_size": size})).collect();
            let slots = discord_json(http().post(format!("{API}/channels/{channel}/attachments")).header("Authorization", &token)
                .config().http_status_as_error(false).build().send_json(json!({"files": wanted})))?;
            let mut attachments = Vec::new();
            for (i, f) in files.iter().enumerate() {
                let slot = slots["attachments"].as_array().and_then(|a| a.iter().find(|a| a["id"].as_u64() == Some(i as u64) || a["id"].as_str() == Some(&i.to_string())))
                    .ok_or("Discord gave no upload slot")?;
                let file = std::fs::File::open(f).map_err(|e| format!("{}: {e}", name(f)))?;
                let body = Counted { file, sent: sent.clone(), ctx: ctx.clone(), painted: std::time::Instant::now() };
                // streamed, not read whole into memory; Content-Length because the storage server wants the size up front
                discord_json(http().put(s(&slot["upload_url"])).header("Content-Length", sizes[i].to_string()).config().http_status_as_error(false).build()
                    .send(ureq::SendBody::from_owned_reader(body))).map_err(|e| format!("{}: {e}", name(f)))?;
                attachments.push(json!({"id": i.to_string(), "filename": sent_as[i], "uploaded_filename": s(&slot["upload_filename"])}));
            }
            discord_json(http().post(format!("{API}/channels/{channel}/messages")).header("Authorization", &token)
                .config().http_status_as_error(false).build().send_json(message_body(json!({"content": content, "attachments": attachments}), reply_to)))?;
            Ok(())
        })();
        done.store(true, Ordering::Relaxed);
        if let Err(error) = r { let _ = tx.send(Ev::UploadFailed { channel, content, files, error }); }
        ctx.request_repaint();
    });
    up
}

/// What an upload over the account's size limit fails with (the app shows a pop-up for it).
pub const TOO_BIG: &str = "the file is bigger than your account's upload limit (10 MB without Nitro)";

/// A Discord answer's JSON, or its error message ("Request entity too large", ...) when it isn't a success.
fn discord_json(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<Value, String> {
    let mut r = r.map_err(|e| e.to_string())?;
    let ok = r.status().is_success();
    let v: Value = r.body_mut().read_json().unwrap_or_default();
    if ok { return Ok(v); }
    Err(match (r.status().as_u16(), v["message"].as_str()) {
        (413, _) | (_, Some("Request entity too large")) => TOO_BIG.to_owned(),
        _ if v["code"] == 40005 => TOO_BIG.to_owned(), // Discord's own code for "Request entity too large"
        (code, Some(m)) => format!("{m} ({code})"),
        (code, None) => format!("HTTP {code}"),
    })
}

/// What a profile card shows.
pub struct Profile {
    pub id: String,
    pub name: String,
    pub username: String,
    pub avatar: String,
    pub banner: String,       // picture URL, empty if none
    pub color: Option<u32>,   // banner colour when there's no picture
    pub pronouns: String,
    pub bio: String,
    pub badges: Vec<(String, String)>,   // (description, icon URL)
    pub accounts: Vec<(String, String)>, // (service, name): Steam, YouTube, …
    pub mutual: Vec<String>,             // guild ids
    pub since: i64,                      // account created, unix seconds (from the snowflake id)
}

fn parse_profile(v: &Value) -> Profile {
    let (u, p) = (&v["user"], &v["user_profile"]);
    let id = s(&u["id"]);
    let banner = u["banner"].as_str().or(p["banner"].as_str())
        .map_or(String::new(), |h| format!("https://cdn.discordapp.com/banners/{id}/{h}.png?size=600"));
    let color = u["banner_color"].as_str().and_then(|c| u32::from_str_radix(c.trim_start_matches('#'), 16).ok())
        .or(u["accent_color"].as_u64().map(|c| c as u32)).filter(|&c| c != 0);
    let avatar = avatar_url(u).replace("size=64", "size=256");
    Profile {
        since: (id.parse::<u64>().unwrap_or(0) >> 22) as i64 / 1000 + 1_420_070_400, // Discord's epoch is 2015
        name: user_name(u), username: s(&u["username"]), avatar, banner, color,
        pronouns: s(&p["pronouns"]), bio: p["bio"].as_str().filter(|b| !b.is_empty()).or(u["bio"].as_str()).unwrap_or_default().to_owned(),
        badges: v["badges"].as_array().into_iter().flatten()
            .map(|b| (s(&b["description"]), format!("https://cdn.discordapp.com/badge-icons/{}.png", s(&b["icon"])))).collect(),
        accounts: v["connected_accounts"].as_array().into_iter().flatten().map(|a| (s(&a["type"]), s(&a["name"]))).collect(),
        mutual: v["mutual_guilds"].as_array().into_iter().flatten().map(|g| s(&g["id"])).collect(),
        id,
    }
}

pub fn fetch_profile(token: String, user: String, tx: Sender<Ev>, ctx: Context) {
    std::thread::spawn(move || {
        let ev = match get(&token, &format!("/users/{user}/profile?with_mutual_guilds=true")) {
            Ok(v) => Ev::Profile(parse_profile(&v)),
            Err(e) => Ev::Status(format!("Couldn't load the profile: {e}")),
        };
        let _ = tx.send(ev);
        ctx.request_repaint();
    });
}

/// Opens (or creates) the DM with someone; the channel comes back as `Ev::DmOpened`.
pub fn open_dm(token: String, user: String, tx: Sender<Ev>, ctx: Context) {
    std::thread::spawn(move || {
        let r = http().post(format!("{API}/users/@me/channels")).header("Authorization", &token)
            .send_json(json!({"recipient_id": user})).and_then(|mut r| r.body_mut().read_json::<Value>());
        let _ = tx.send(match r {
            Ok(c) => Ev::DmOpened(parse_dms(&json!({"private_channels": [c]})).channels.remove(0)),
            Err(e) => Ev::Status(format!("Couldn't open the DM: {e}")),
        });
        ctx.request_repaint();
    });
}

/// The 50 messages before `before`, for scrolling back.
pub fn fetch_older(token: String, channel: String, before: String, tx: Sender<Ev>, ctx: Context) {
    std::thread::spawn(move || {
        let ev = match get(&token, &format!("/channels/{channel}/messages?limit=50&before={before}")) {
            Ok(v) => Ev::Older(channel, before, Ok(v.as_array().into_iter().flatten().rev().map(parse_msg).collect())),
            Err(e) => Ev::Older(channel, before, Err(format!("Couldn't load older messages: {e}"))),
        };
        let _ = tx.send(ev);
        ctx.request_repaint();
    });
}

/// "name", "@name" or the old "name#1234", as the Add Friend box takes them, into Discord's request body.
fn friend_body(input: &str) -> Value {
    let name = input.trim().trim_start_matches('@');
    match name.rsplit_once('#') {
        Some((n, d)) if d.len() == 4 && d.bytes().all(|b| b.is_ascii_digit()) => json!({"username": n, "discriminator": d.parse::<u16>().unwrap_or(0)}),
        _ => json!({"username": name, "discriminator": null}),
    }
}

/// What Discord's refusal of a relationship change means, in the words its own app uses where it has them.
fn friend_error(v: &Value) -> String {
    if !v["captcha_key"].is_null() || !v["captcha_sitekey"].is_null() {
        return "Discord wants a captcha for this one: send it from the Discord app or website.".into();
    }
    match v["code"].as_u64() {
        Some(80004) => "Hm, didn't work. Double check that the username is correct.".into(),
        Some(80007) => "You're already friends with that user!".into(),
        Some(80000) => "That user isn't accepting friend requests.".into(),
        _ => v["message"].as_str().map_or("Something went wrong. Try again.".to_owned(), str::to_owned),
    }
}

/// One relationship call (POST/PUT with a JSON body, or DELETE). Err: why not, readable.
fn friend_call(token: &str, method: &str, path: &str, body: Value) -> Result<(), String> {
    let url = format!("{API}{path}");
    let r = match method {
        "POST" => http().post(&url).config().http_status_as_error(false).build().header("Authorization", token).send_json(body),
        "PUT" => http().put(&url).config().http_status_as_error(false).build().header("Authorization", token).send_json(body),
        _ => http().delete(&url).config().http_status_as_error(false).build().header("Authorization", token).call(),
    };
    let mut r = r.map_err(|e| format!("Couldn't reach Discord: {e}"))?;
    if r.status().is_success() { return Ok(()); }
    Err(friend_error(&r.body_mut().read_json::<Value>().unwrap_or_default()))
}

/// Sends a friend request by username; how it went comes back as Ev::FriendRequest. The new pending request
/// itself arrives from the gateway (RELATIONSHIP_ADD), like every other change.
pub fn send_friend_request(token: String, username: String, tx: Sender<Ev>, ctx: Context) {
    std::thread::spawn(move || {
        let name = username.trim().trim_start_matches('@').to_owned();
        let r = friend_call(&token, "POST", "/users/@me/relationships", friend_body(&username))
            .map(|()| format!("Success! Your friend request to {name} was sent."));
        let _ = tx.send(Ev::FriendRequest(r));
        ctx.request_repaint();
    });
}

/// `set`: FRIEND sends a request or accepts theirs, BLOCKED blocks. None removes the friend, ignores their request, cancels ours or unblocks.
pub fn set_relationship(token: String, user: String, set: Option<u8>, tx: Sender<Ev>, ctx: Context) {
    std::thread::spawn(move || {
        let path = format!("/users/@me/relationships/{user}");
        let body = if set == Some(BLOCKED) { json!({"type": BLOCKED}) } else { json!({}) };
        if let Err(e) = friend_call(&token, if set.is_some() { "PUT" } else { "DELETE" }, &path, body) {
            let _ = tx.send(Ev::Status(e));
            ctx.request_repaint();
        }
    });
}

/// Fire-and-forget REST call on its own thread; failures show in the status line.
fn rest(token: String, method: &'static str, path: String, body: Option<Value>, what: &'static str, tx: Sender<Ev>, ctx: Context) {
    std::thread::spawn(move || {
        let url = format!("{API}{path}");
        let r = match (method, body) {
            ("POST", Some(b)) => http().post(&url).header("Authorization", &token).send_json(b),
            ("PATCH", Some(b)) => http().patch(&url).header("Authorization", &token).send_json(b),
            ("PUT", _) => http().put(&url).header("Authorization", &token).send_empty(),
            _ => http().delete(&url).header("Authorization", &token).call(),
        }.map(|mut r| r.body_mut().read_to_vec()); // a reply left unread would close the connection
        if let Err(e) = r {
            let _ = tx.send(Ev::Status(format!("{what}: {e}")));
            ctx.request_repaint();
        }
    });
}

/// Percent-encodes everything but unreserved URL characters (emoji in reaction paths).
fn percent(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~:".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// Rings the other people in a DM / group DM once we've joined its call.
pub fn ring(token: String, channel: String) {
    std::thread::spawn(move || {
        let _ = http().post(format!("{API}/channels/{channel}/call/ring")).header("Authorization", &token)
            .send_json(json!({"recipients": null}));
    });
}

/// Gateway op 4: join (`channel` Some) or leave (None) a voice channel or DM call.
pub fn voice_state_cmd(guild: Option<&str>, channel: Option<&str>, mute: bool, deaf: bool, video: bool) -> String {
    json!({"op": 4, "d": {"guild_id": guild, "channel_id": channel, "self_mute": mute, "self_deaf": deaf, "self_video": video}}).to_string()
}

/// Gateway op 3: our status (online / idle / dnd / invisible) and custom status, until this session ends.
pub fn presence_cmd(status: &str, custom: &str) -> String {
    let custom = custom.trim();
    let activities = if custom.is_empty() { json!([]) } else { json!([{"name": "Custom Status", "type": 4, "state": custom}]) };
    json!({"op": 3, "d": {"status": status, "since": 0, "activities": activities, "afk": false}}).to_string()
}

/// Discord's own GIF search (the picker in the official app uses it too).
pub fn search_gifs(token: String, query: String, tx: Sender<Ev>, ctx: Context) {
    std::thread::spawn(move || {
        let r = http().get(format!("{API}/gifs/search")).header("Authorization", &token)
            .query("q", &query).query("media_format", "tinygif").query("provider", "tenor").query("locale", "en-US")
            .call().and_then(|mut r| r.body_mut().read_json::<Value>());
        let _ = tx.send(match r {
            Ok(v) => Ev::Gifs(v.as_array().into_iter().flatten().map(|g| {
                let (w, h) = dims(g);
                Gif { preview: s(&g["src"]), url: s(&g["url"]), w, h }
            }).collect()),
            Err(e) => Ev::Status(format!("GIF search failed: {e}")),
        });
        ctx.request_repaint();
    });
}

#[cfg(test)]
mod tests {
    /// Commands queue in order, and the last ones before the app goes (leaving the call on quit) aren't lost.
    #[test]
    fn commands_queue_until_sent() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut pending = vec!["held from before".to_owned()];
        tx.send("a".to_owned()).unwrap();
        assert!(!super::take_cmds(&rx, &mut pending));
        tx.send("leave".to_owned()).unwrap();
        drop(tx);
        assert!(super::take_cmds(&rx, &mut pending));
        assert_eq!(pending, ["held from before", "a", "leave"]);
    }

    /// Two messages from one zlib stream, as the gateway sends them (sync flush after each).
    #[test]
    fn zlib_stream() {
        use flate2::{Compress, Compression, FlushCompress};
        let mut c = Compress::new(Compression::default(), true);
        let mut z = flate2::write::ZlibDecoder::new(Vec::new());
        for msg in [r#"{"op":10}"#, r#"{"op":0,"t":"READY"}"#] {
            let mut out = Vec::with_capacity(256);
            c.compress_vec(msg.as_bytes(), &mut out, FlushCompress::Sync).unwrap();
            assert!(out.ends_with(&[0, 0, 0xff, 0xff]));
            assert_eq!(super::inflate(&mut z, &out).unwrap().unwrap(), msg);
        }
        // one payload in two websocket messages: nothing until the suffix, then all of it
        let msg = r#"{"op":0,"t":"MESSAGE_CREATE","d":{"content":"héllo"}}"#;
        let mut out = Vec::with_capacity(256);
        c.compress_vec(msg.as_bytes(), &mut out, FlushCompress::Sync).unwrap();
        let (a, b) = out.split_at(out.len() / 2);
        assert_eq!(super::inflate(&mut z, a).unwrap(), None);
        assert_eq!(super::inflate(&mut z, b).unwrap().unwrap(), msg);
    }

    use super::*;

    #[test]
    fn finds_and_reads_invites() {
        let text = "join https://discord.gg/Abc-12 or <https://discord.com/invite/xyz99?event=1> also discord.gg/Abc-12 \
            and ptb.discordapp.com/invite/q1 but not discord.gg/ or notdiscord.gg/abc or https://discord.com/channels/1/2";
        assert_eq!(invite_codes(text), ["Abc-12", "xyz99", "q1"]);
        let inv = parse_invite(&json!({"code": "Abc-12", "guild": {"id": "5", "name": "Cats", "icon": "ff"},
            "approximate_presence_count": 1200, "approximate_member_count": 34567})).unwrap();
        assert_eq!((inv.guild_id.as_str(), inv.name.as_str(), inv.online, inv.members), ("5", "Cats", 1200, 34567));
        assert_eq!(inv.icon, "https://cdn.discordapp.com/icons/5/ff.png?size=96");
        let group = parse_invite(&json!({"channel": {"id": "9", "type": 3, "recipients": [{"username": "a"}, {"global_name": "B"}]}})).unwrap();
        assert_eq!((group.guild_id.as_str(), group.name.as_str(), group.icon.as_str()), ("", "a, B", ""));
        assert!(parse_invite(&json!({"message": "Unknown Invite", "code": 10006})).is_none());
    }

    #[test]
    fn resumes_on_the_sessions_own_server() {
        let r = Resume { session_id: "s".into(), url: "wss://gateway-us-east1-b.discord.gg".into(), seq: json!(42) };
        assert_eq!(gateway_url(Some(&r)), "wss://gateway-us-east1-b.discord.gg/?v=10&encoding=json&compress=zlib-stream");
        assert_eq!(gateway_url(None), GATEWAY);
        let odd = Resume { url: String::new(), ..r }; // READY without one: the main gateway still works for a resume
        assert_eq!(gateway_url(Some(&odd)), GATEWAY);
    }

    #[test]
    fn parses_guild_dms_and_msgs() {
        let g = parse_guild(&json!({"id": "1", "name": "G", "channels": [
            {"id": "b", "name": "two", "type": 0, "position": 2},
            {"id": "v", "name": "voice", "type": 2, "position": 0},
            {"id": "a", "name": "one", "type": 5, "position": 1}]})).unwrap();
        assert_eq!(g.channels.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["a", "b", "v"]); // text before voice, as in Discord
        assert!(g.channels[2].voice && g.channels[2].name == "🔊 voice" && !g.channels[0].voice);
        // categories: loose channels first, then each category in its own position, whatever the channels' positions
        let g = parse_guild(&json!({"id": "1", "name": "G", "channels": [
            {"id": "k2", "name": "Games", "type": 4, "position": 1},
            {"id": "k1", "name": "Info", "type": 4, "position": 0},
            {"id": "g", "name": "lfg", "type": 0, "position": 0, "parent_id": "k2"},
            {"id": "r", "name": "rules", "type": 0, "position": 5, "parent_id": "k1"},
            {"id": "gv", "name": "party", "type": 2, "position": 0, "parent_id": "k2"},
            {"id": "x", "name": "loose", "type": 0, "position": 9},
            {"id": "o", "name": "orphan", "type": 0, "position": 1, "parent_id": "gone"}]})).unwrap();
        let msg = |id: &str| json!({"id": id, "content": format!("pinned {id}"), "author": {"id": "1", "username": "u"}, "timestamp": "2024-03-05T14:07:00+00:00"});
        let pins = parse_pins(&json!({"items": [{"pinned_at": "2024-03-06T00:00:00+00:00", "message": msg("2")}, {"pinned_at": "x", "message": msg("1")}], "has_more": false}));
        assert_eq!(pins.iter().map(|m| (m.id.as_str(), m.content.as_str())).collect::<Vec<_>>(), [("2", "pinned 2"), ("1", "pinned 1")]);
        assert_eq!(parse_pins(&json!([msg("7")]))[0].id, "7"); // the older endpoint's bare array
        assert!(parse_pins(&json!({"items": []})).is_empty());
        let order: Vec<(&str, &str)> = g.channels.iter().map(|c| (c.id.as_str(), c.category.as_str())).collect();
        assert_eq!(order, [("o", ""), ("x", ""), ("r", "Info"), ("g", "Games"), ("gv", "Games")]);
        assert!(parse_guild(&json!({"id": "2", "unavailable": true})).is_none());
        assert_eq!(parse_guild(&json!({"id": "3", "properties": {"name": "P", "owner_id": "42"}})).unwrap().owner, "42");

        let dms = parse_dms(&json!({"private_channels": [
            {"id": "old", "last_message_id": "5", "recipients": [{"username": "x"}]},
            {"id": "new", "last_message_id": "9", "recipients": [{"username": "y", "global_name": "Y"}]}]}));
        assert_eq!((dms.channels[0].id.as_str(), dms.channels[0].name.as_str()), ("new", "Y"));

        let m = parse_msg(&json!({"channel_id": "c", "content": "hi", "author": {"username": "u"},
            "timestamp": "2026-01-01T00:00:00+00:00", "attachments": [{"filename": "f.png", "url": "http://x"}]}));
        assert_eq!((m.author.as_str(), m.content.as_str(), m.media.len()), ("u", "hi", 1));
        assert!(matches!(&m.media[0], Media::File { name, .. } if name == "f.png")); // no content_type: plain file
        assert!(matches!(parse_attachment(&json!({"content_type": "audio/mpeg", "url": "u", "filename": "a.mp3"})), Media::Audio { .. }));
        assert!(matches!(parse_attachment(&json!({"url": "u", "filename": "song.FLAC"})), Media::Audio { .. })); // no content_type, audio name
        assert!(m.when > 0 && m.dm);

        assert_eq!(avatar_url(&json!({"id": "80351110224678912", "avatar": "abc"})),
            "https://cdn.discordapp.com/avatars/80351110224678912/abc.png?size=64");
        assert_eq!(avatar_url(&json!({"id": "1", "discriminator": "1337", "avatar": null})), "https://cdn.discordapp.com/embed/avatars/2.png");
        assert_eq!(avatar_url(&json!({"id": "80351110224678912", "discriminator": "0"})),
            format!("https://cdn.discordapp.com/embed/avatars/{}.png", (80351110224678912u64 >> 22) % 6));
    }

    #[test]
    fn parses_media() {
        let a = |j: Value| parse_attachment(&j);
        assert!(matches!(a(json!({"content_type": "image/png", "url": "u", "proxy_url": "https://p/x.png?ex=1", "width": 800, "height": 600})),
            Media::Image { url, link, .. } if url == "https://p/x.png?ex=1&width=800&height=600" && link == "u"));
        assert!(matches!(a(json!({"content_type": "image/gif", "url": "u", "proxy_url": "p"})), Media::Image { url, .. } if url == "p"));
        assert!(matches!(a(json!({"content_type": "video/mp4", "url": "u", "proxy_url": "p"})), Media::Video { thumb, .. } if thumb == "p?format=jpeg"));
        assert!(matches!(a(json!({"content_type": "audio/ogg", "flags": 8192, "duration_secs": 2.5, "waveform": "AAD/", "url": "u"})),
            Media::Voice { secs, wave, .. } if secs == 2.5 && wave == [0, 0, 255]));

        let gif = parse_embed(&json!({"type": "gifv", "url": "https://tenor.com/view/x",
            "video": {"url": "https://media.tenor.com/abcAAAPo/cat.mp4", "width": 200, "height": 100}})).unwrap();
        assert!(matches!(gif, Media::Image { url, w, .. } if url == "https://media.tenor.com/abcAAAAC/cat.gif" && w == 200.0));
        let m = parse_msg(&json!({"content": "https://tenor.com/view/x", "author": {}, "embeds": [{"type": "gifv", "url": "https://tenor.com/view/x",
            "video": {"url": "https://other.example/v.mp4"}, "thumbnail": {"proxy_url": "t"}}]}));
        assert!(m.content.is_empty() && matches!(&m.media[0], Media::Video { thumb, .. } if thumb == "t"));

        assert_eq!(fit(800.0, 600.0), (400.0, 300.0));
        assert_eq!(fit(100.0, 50.0), (100.0, 50.0));
    }

    #[test]
    fn parses_mentions_replies_reactions() {
        let m = parse_msg(&json!({"id": "1", "author": {"username": "a"}, "content": "hi <@5> and <@!5>",
            "mentions": [{"id": "5", "username": "bob", "global_name": "Bob"}],
            "referenced_message": {"id": "9", "author": {"username": "c"}, "content": "earlier <@5>", "mentions": [{"id": "5", "username": "bob"}]},
            "reactions": [{"count": 3, "me": true, "emoji": {"name": "👍", "id": null}}, {"count": 1, "emoji": {"name": "pog", "id": "77"}}]}));
        assert_eq!(m.content, "hi @Bob and @Bob");
        assert_eq!(m.raw, "hi <@5> and <@!5>"); // editing must send the mentions back, not the names
        assert_eq!(m.reply, Some(Reply { id: "9".into(), author: "c".into(), text: "earlier @bob".into() }));
        assert_eq!((m.reactions[0].key.as_str(), m.reactions[0].count, m.reactions[0].me), ("👍", 3, true));
        assert_eq!((m.reactions[1].key.as_str(), m.reactions[1].emoji.as_str()), ("pog:77", ":pog:"));
        assert_eq!(percent("👍"), "%F0%9F%91%8D");
        assert_eq!(percent("pog:77"), "pog:77");
    }

    #[test]
    fn forwards_show_the_original() {
        let mut m = parse_msg(&json!({"id": "1", "content": "", "author": {"id": "2", "username": "a"}, "message_reference": {"type": 1},
            "message_snapshots": [{"message": {"content": "the **news** <@5>", "mentions": [{"id": "5", "username": "bob"}], "attachments": [{"filename": "a.zip", "url": "u", "size": 3}]}}]}));
        assert_eq!((m.content.as_str(), m.media.len(), m.forwarded), ("the **news** @bob", 1, true));
        apply_edit(&mut m, &json!({"content": "", "attachments": [], "embeds": []}), true, |_| {});
        assert_eq!((m.content.as_str(), m.media.len()), ("the **news** @bob", 1));
    }

    #[test]
    fn builds_messages_and_searches() {
        assert_eq!(message_body(json!({"content": "hi"}), None), json!({"content": "hi"}));
        assert_eq!(message_body(json!({"content": "hi"}), Some(("7".into(), true))), json!({"content": "hi", "message_reference": {"message_id": "7"}}));
        let quiet = message_body(json!({"content": "@silent hi"}), Some(("7".into(), false)));
        assert_eq!((quiet["content"].as_str(), quiet["flags"].as_u64(), quiet["allowed_mentions"]["replied_user"].as_bool()), (Some("hi"), Some(4096), Some(false)));

        for t in ["@silent\nhi", "@silent   hi"] { assert_eq!(message_body(json!({"content": t}), None), json!({"content": "hi", "flags": 4096})); }
        assert_eq!(message_body(json!({"content": "@silent", "attachments": []}), None)["content"], "");
        for t in ["@silently", "@silent", "a @silent b"] { assert_eq!(message_body(json!({"content": t}), None), json!({"content": t})); }

        let hidden = parse_msg(&json!({"content": "||https://a.b/c.png||", "attachments": [{"filename": "SPOILER_x.png", "content_type": "image/png"}, {"filename": "y.png", "content_type": "image/png"}],
            "embeds": [{"type": "image", "url": "https://a.b/c.png", "thumbnail": {"proxy_url": "p"}}]}));
        assert_eq!(hidden.media.iter().map(|m| matches!(m, Media::Spoiler(_))).collect::<Vec<_>>(), [true, false, true]);

        let id = |n: &str| (n == "bob").then(|| "5".to_owned());
        assert_eq!(search_params("from:@bob  has:image cute cat&dog", id), "&author_id=5&has=image&content=cute%20cat%26dog");
        assert_eq!(search_params("from:nobody has:x", id), "&content=from:nobody%20has:x");
        assert_eq!(search_params("  ", id), "");
        let (total, hits) = parse_found(&json!({"total_results": 40, "messages": [[{"id": "1"}, {"id": "2", "hit": true}], [{"id": "3"}], []]})).unwrap();
        assert_eq!((total, hits.iter().map(|m| m.id.as_str()).collect::<Vec<_>>()), (40, vec!["2", "3"]));
        assert!(parse_found(&json!({"code": 110000})).is_err());

        assert_eq!(message_link("https://discord.com/channels/1/2/3"), Some(("2", Some("3"))));
        assert_eq!(message_link("https://ptb.discord.com/channels/@me/2"), Some(("2", None)));
        for url in ["https://discord.com/channels/1", "https://discord.com/channels/1/x/3", "https://evil.com/discord.com/channels/1/2", "https://discord.com/app"] { assert_eq!(message_link(url), None); }
        assert!(presence_cmd("dnd", " busy ").contains(r#""state":"busy""#));
    }

    #[test]
    fn member_list_updates() {
        let member = |id: &str, status: &str| json!({"member": {"user": {"id": id, "username": format!("u{id}")}, "presence": {"status": status}}});
        let d = json!({"guild_id": "g", "ops": [
            {"op": "SYNC", "range": [0, 99], "items": [{"group": {"id": "online", "count": 2}}, member("1", "online"), member("2", "dnd"),
                {"group": {"id": "offline", "count": 1}}, member("3", "offline")]},
            {"op": "INSERT", "index": 3, "item": member("4", "idle")},
            {"op": "UPDATE", "index": 0, "item": {"group": {"id": "online", "count": 3}}},
            {"op": "DELETE", "index": 5},
            {"op": "INVALIDATE", "range": [100, 199]}]});
        let ops = list_ops(&d);
        assert_eq!(ops.len(), 4); // INVALIDATE left out
        let mut list = Vec::new();
        apply_list_ops(&mut list, ops);
        let ids: Vec<String> = list.iter().map(|i| match i { ListItem::Group { id, count } => format!("{id}:{count}"), ListItem::Member { id, .. } => id.clone() }).collect();
        assert_eq!(ids, ["online:3", "1", "2", "4", "offline:1"]); // 4 put in, 3 taken out
        assert!(matches!(&list[2], ListItem::Member { name, status, .. } if name == "u2" && status == "dnd"));
        let nick = list_item(&json!({"member": {"nick": "Nick", "user": {"id": "9", "username": "real"}}})).unwrap();
        assert!(matches!(nick, ListItem::Member { name, status, .. } if name == "Nick" && status == "offline"));
        // a later SYNC further down grows the list; one at the top replaces in place
        apply_list_ops(&mut list, vec![ListOp::Sync(6, vec![ListItem::Group { id: "x".into(), count: 0 }])]);
        assert_eq!(list.len(), 7);
        apply_list_ops(&mut list, vec![ListOp::Delete(99), ListOp::Update(99, ListItem::Group { id: "y".into(), count: 0 })]); // out of range: ignored
        assert_eq!(list.len(), 7);
    }

    #[test]
    fn friends_and_requests() {
        let d = json!({"relationships": [{"id": "1", "type": 1, "user": {"id": "1", "username": "ann"}}, {"id": "2", "type": 3},
            {"user_id": "3", "type": 4}, {"id": "4"}]}); // the last has no type: skipped
        assert_eq!(ready_relationships(&d), [("1".into(), FRIEND), ("2".into(), INCOMING), ("3".into(), OUTGOING)]);
        assert!(ready_users(&d).iter().any(|(id, name, _, _)| id == "1" && name == "ann")); // names come along
        assert_eq!(friend_body(" @Ann "), json!({"username": "Ann", "discriminator": null}));
        assert_eq!(friend_body("old#0420"), json!({"username": "old", "discriminator": 420}));
        assert_eq!(friend_body("odd#name"), json!({"username": "odd#name", "discriminator": null}));
        assert_eq!(friend_error(&json!({"code": 80004, "message": "No users with DiscordTag exist"})), "Hm, didn't work. Double check that the username is correct.");
        assert!(friend_error(&json!({"captcha_key": ["captcha-required"], "captcha_sitekey": "x"})).contains("captcha"));
        assert_eq!(friend_error(&json!({"code": 1, "message": "Nope"})), "Nope"); // anything else: Discord's own words
    }

    #[test]
    fn parses_activities_embeds_calls() {
        assert_eq!(activity(&json!([{"type": 0, "name": "Rocket League"}])), "Playing Rocket League");
        assert_eq!(activity(&json!([{"type": 2, "name": "Spotify"}, {"type": 4, "state": "chess", "emoji": {"name": "♟"}}])), "♟ chess");
        assert_eq!(activity(&json!([])), "");
        let e = parse_embed(&json!({"type": "link", "url": "https://dafont.com", "title": "911 Porscha Font", "description": "d", "provider": {"name": "dafont"}}));
        assert!(matches!(e, Some(Media::Embed { title, site, .. }) if title == "911 Porscha Font" && site == "dafont"));
        let yt = parse_embed(&json!({"type": "video", "url": "https://youtu.be/x", "title": "T", "provider": {"name": "YouTube"}, "author": {"name": "Chan"},
            "thumbnail": {"proxy_url": "t", "width": 1280, "height": 720}}));
        assert!(matches!(yt, Some(Media::Embed { title, author, big: Some(b), .. }) if title == "T" && author == "Chan" && matches!(*b, Media::Video { ref thumb, .. } if thumb == "t")));
        let m = parse_msg(&json!({"type": 3, "author": {"username": "v"}, "content": ""}));
        assert_eq!(m.kind, 3);
        let dms = parse_dms(&json!({"private_channels": [{"id": "g", "type": 3, "owner_id": "2", "recipients": [{"id": "1"}, {"id": "2"}, {"id": "3"}]}]}));
        assert_eq!(dms.channels[0].members, ["1", "2", "3"]);
        assert_eq!(dms.channels[0].owner, "2");
        assert_eq!(call_connect_cmd("5"), r#"{"d":{"channel_id":"5"},"op":13}"#);
    }

    #[test]
    fn parses_profiles() {
        let p = parse_profile(&json!({"user": {"id": "824262617601146900", "username": "u", "global_name": "U", "avatar": "a", "banner": "b", "banner_color": "#ff0000"},
            "user_profile": {"bio": "hi", "pronouns": "they/them"}, "badges": [{"description": "Nitro", "icon": "i"}],
            "connected_accounts": [{"type": "steam", "name": "S"}], "mutual_guilds": [{"id": "9"}]}));
        assert_eq!((p.name.as_str(), p.bio.as_str(), p.pronouns.as_str(), p.color), ("U", "hi", "they/them", Some(0xff0000)));
        assert_eq!(p.banner, "https://cdn.discordapp.com/banners/824262617601146900/b.png?size=600");
        assert!(p.avatar.ends_with("size=256"));
        assert_eq!((p.badges[0].1.as_str(), p.accounts.len(), p.mutual.as_slice()), ("https://cdn.discordapp.com/badge-icons/i.png", 1, &["9".to_owned()][..]));
        assert_eq!(chrono::DateTime::from_timestamp(p.since, 0).unwrap().format("%Y").to_string(), "2021"); // from the snowflake
    }

    #[test]
    fn parses_edits() {
        // Real user edit: updates content, resolves mentions + channels, records MessageLogger history, marks edited
        let mut m = parse_msg(&json!({"id": "m", "channel_id": "c", "content": "old", "author": {"username": "bob", "global_name": "Bob"},
            "attachments": [{"filename": "doc.pdf", "url": "https://cdn/doc.pdf", "size": 42}]}));
        assert!(m.edited.is_none() && m.attachments == 1 && m.media.len() == 1);
        // Partial embed unfurl (no content, no attachments, no edited_timestamp) keeps attachments and does not mark edited
        apply_edit(&mut m, &json!({"id": "m", "channel_id": "c", "embeds": [{"type": "link", "url": "https://x.com", "title": "X"}]}), true, |_| {});
        assert!(m.edited.is_none() && m.history.is_empty() && m.media.len() == 2);
        // Real text edit
        apply_edit(&mut m, &json!({"id": "m", "channel_id": "c", "content": "new <#9>", "edited_timestamp": "2026-01-01T00:00:00+00:00"}), true,
            |t| *t = t.replace("<#9>", "#general"));
        assert!(m.edited == Some(1_767_225_600) && m.content == "new #general" && m.raw == "new <#9>" && m.history == ["old"] && m.media.len() == 2);
        // Partial GIF unfurl hides raw Tenor URL without marking message edited or polluting history
        let mut gif = parse_msg(&json!({"id": "g", "channel_id": "c", "content": "https://tenor.com/view/cat-1", "author": {"username": "a"}}));
        apply_edit(&mut gif, &json!({"id": "g", "channel_id": "c", "embeds": [{"type": "gifv", "url": "https://tenor.com/view/cat-1",
            "video": {"url": "https://media.tenor.com/abcAAAPo/cat.mp4", "width": 200, "height": 100}}]}), true, |_| {});
        assert!(gif.edited.is_none() && gif.content.is_empty() && gif.history.is_empty() && gif.media.len() == 1);
        // Partial FakeNitro emoji unfurl suppresses duplicate image embed
        let emoji_url = "https://cdn.discordapp.com/emojis/99.webp?size=48&name=pog";
        let mut fn_msg = parse_msg(&json!({"id": "f", "channel_id": "c", "content": format!("hi [pog]({emoji_url})"), "author": {"username": "a"}}));
        apply_edit(&mut fn_msg, &json!({"id": "f", "channel_id": "c", "embeds": [{"type": "image", "url": emoji_url, "thumbnail": {"proxy_url": "p"}}]}), true, |_| {});
        assert!(fn_msg.media.is_empty() && fn_msg.edited.is_none());
    }

    #[test]
    fn splits_custom_emoji() {
        assert_eq!(segments("hi <:wave:123> and <a:spin:45>!"), [
            Seg::Text("hi "), Seg::Emoji { name: "wave", url: "https://cdn.discordapp.com/emojis/123.png?size=48".into() },
            Seg::Text(" and "), Seg::Emoji { name: "spin", url: "https://cdn.discordapp.com/emojis/45.gif?size=48".into() }, Seg::Text("!")]);
        assert_eq!(segments("a < b <:x:> <@123>"), [Seg::Text("a < b <:x:> <@123>")]);
        assert_eq!(segments(""), []);
        // FakeNitro: raw and hyperlinked emoji URLs render inline as emoji
        assert_eq!(segments("hi [pog](https://cdn.discordapp.com/emojis/99.webp?size=48&name=pog) and https://cdn.discordapp.com/emojis/77.gif?size=48&name=spin!"), [
            Seg::Text("hi "), Seg::Emoji { name: "pog", url: "https://cdn.discordapp.com/emojis/99.png?size=48".into() },
            Seg::Text(" and "), Seg::Emoji { name: "spin", url: "https://cdn.discordapp.com/emojis/77.gif?size=48".into() }, Seg::Text("!")]);
        assert_eq!(fake_nitro_rewrite("<:pog:99>", |_, _| false), "https://cdn.discordapp.com/emojis/99.webp?size=48&name=pog");
        assert_eq!(fake_nitro_rewrite("hi <:pog:99> <a:spin:77> `:no:` `<:x:1>`", |id, anim| id == "99" && !anim),
            "hi <:pog:99> [spin](https://cdn.discordapp.com/emojis/77.gif?size=48&name=spin) `:no:` `<:x:1>`");
        // Duplicate FakeNitro image embeds are suppressed; native sticker_items become images
        let (c, m) = parse_body(&json!({
            "content": "hi [pog](https://cdn.discordapp.com/emojis/99.webp?size=48&name=pog)",
            "embeds": [{"type": "image", "url": "https://cdn.discordapp.com/emojis/99.webp?size=48&name=pog", "thumbnail": {"proxy_url": "https://p", "width": 48, "height": 48}}],
            "sticker_items": [{"id": "55", "name": "wave", "format_type": 1}, {"id": "56", "name": "lot", "format_type": 3}]
        }));
        assert_eq!(c, "hi [pog](https://cdn.discordapp.com/emojis/99.webp?size=48&name=pog)");
        assert_eq!(m.len(), 1);
        assert!(matches!(&m[0], Media::Image { url, .. } if url == "https://media.discordapp.net/stickers/55.png?size=160"));
    }

    #[test]
    fn splits_unicode_emoji() {
        assert_eq!(segments("hi 👋🏽 ok 👨‍👩‍👧!"), [Seg::Text("hi "), Seg::Unicode("👋🏽"), Seg::Text(" ok "), Seg::Unicode("👨‍👩‍👧"), Seg::Text("!")]);
        assert_eq!(segments("❤️🇬🇧"), [Seg::Unicode("❤️"), Seg::Unicode("🇬🇧")]);
        assert_eq!(segments("1 © ™ # *"), [Seg::Text("1 © ™ # *")]); // these have Twemoji too but are text here
        assert!(twemoji("😀").is_some_and(|png| png.starts_with(b"\x89PNG")));
    }

    #[test]
    fn dm_icons_and_presence() {
        let dms = parse_dms(&json!({"private_channels": [
            {"id": "1", "recipients": [{"id": "9", "username": "x", "avatar": "h"}]},
            {"id": "2", "icon": "g", "recipients": [{"id": "8"}, {"id": "7"}]},
            {"id": "3", "recipients": [{"id": "8"}, {"id": "7"}]}]}));
        let c: Vec<(&str, &str)> = dms.channels.iter().map(|c| (c.icon.as_str(), c.user_id.as_str())).collect();
        assert_eq!(c, [("https://cdn.discordapp.com/avatars/9/h.png?size=64", "9"),
            ("https://cdn.discordapp.com/channel-icons/2/g.png?size=64", ""), ("", "")]);

        let ready = json!({"presences": [{"user": {"id": "9"}, "status": "idle"}],
            "merged_presences": {"friends": [{"user_id": "8", "status": "dnd"}], "guilds": [[{"user_id": "7", "status": "online"}]]},
            "guilds": [{"presences": [{"user": {"id": "6"}}]}]});
        let got: Vec<(String, String)> = ready_presences(&ready).into_iter().map(|(id, p)| (id, p.status)).collect();
        assert_eq!(got, [("9", "idle"), ("8", "dnd"), ("7", "online"), ("6", "offline")].map(|(a, b)| (a.to_owned(), b.to_owned())));
        let (_, p) = presence(&json!({"user": {"id": "1"}, "status": "online", "client_status": {"desktop": "online", "mobile": "idle"}})).unwrap();
        assert_eq!(p.platforms, ["desktop", "mobile"]);
    }
}

#[cfg(test)]
mod live {
    use super::*;


    /// `cargo test -- --ignored gateway_live`: a bad token must end in AuthFailed, not a reconnect loop.
    #[test]
    #[ignore]
    fn gateway_live() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (_cmds, cmd_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || run_gateway("not-a-token".into(), tx, Context::default(), cmd_rx, None, Default::default()));
        loop {
            match rx.recv_timeout(Duration::from_secs(30)).expect("no answer within 30s") {
                Ev::AuthFailed => break,
                Ev::Status(m) => println!("{m}"),
                _ => {}
            }
        }
    }
}
