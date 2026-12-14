//! Updates: checks GitHub for a newer release, downloads its installer inside the app and runs it.

use crate::discord::Ev;
use eframe::egui::{Context, ViewportCommand};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::error::Error;
use std::io::{BufWriter, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

const LATEST: &str = "https://api.github.com/repos/Varmite/Dancord/releases/latest";
const DOWNLOADS: &str = "https://github.com/Varmite/Dancord/releases/download/"; // installers only ever come from here
pub const FAILED: u32 = u32::MAX; // progress value: the download failed, offer the button again

#[derive(Clone)]
pub struct Release {
    pub version: String,
    url: String,
    size: u64,
    sha256: Option<String>, // hex, from GitHub's asset digest when it has one
}

/// "1.2.3" or "v1.2.3" as comparable numbers; None for anything else.
fn parse(v: &str) -> Option<(u32, u32, u32)> {
    let mut it = v.trim_start_matches('v').split('.').map(|n| n.parse().ok());
    let version = (it.next()??, it.next()??, it.next()??);
    it.next().is_none().then_some(version)
}

/// The installer of `latest` (GitHub's release JSON), if it's newer than `current`.
fn newer(latest: &Value, current: &str) -> Option<Release> {
    let tag = latest["tag_name"].as_str()?;
    if parse(tag)? <= parse(current)? { return None; }
    let asset = latest["assets"].as_array()?.iter().find(|a| a["name"].as_str().is_some_and(|n| n.ends_with("-setup.exe")))?;
    let url = asset["browser_download_url"].as_str().filter(|u| u.starts_with(DOWNLOADS))?;
    Some(Release { version: tag.trim_start_matches('v').to_owned(), url: url.to_owned(), size: asset["size"].as_u64()?,
        sha256: asset["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")).map(str::to_lowercase) })
}

/// Looks once, in the background; a newer release arrives as Ev::Update. Offline or rate-limited: just logged,
/// unless `asked` (the Check for Updates button): then every outcome also comes back as Ev::UpdateNote.
pub fn check(asked: bool, tx: Sender<Ev>, ctx: Context) {
    std::thread::spawn(move || {
        let latest = (|| -> Result<Value, Box<dyn Error>> {
            Ok(ureq::get(LATEST).header("User-Agent", "dancord").header("Accept", "application/vnd.github+json").call()?.body_mut().read_json()?)
        })();
        let note = match latest {
            Ok(v) => match newer(&v, env!("CARGO_PKG_VERSION")) {
                Some(r) => {
                    let note = format!("Dancord {} is out: use Update now at the top.", r.version);
                    let _ = tx.send(Ev::Update(r));
                    note
                }
                None => format!("You're up to date ({}).", env!("CARGO_PKG_VERSION")),
            },
            Err(e) => {
                let _ = tx.send(Ev::Log(format!("update check failed: {e}")));
                format!("Couldn't check for updates: {e}")
            }
        };
        if asked { let _ = tx.send(Ev::UpdateNote(note)); }
        ctx.request_repaint();
    });
}

/// Downloads the installer (progress 0–100 into `progress`), checks it, runs it silently and closes the app;
/// the installer replaces this version and starts the new one.
pub fn install(r: Release, progress: Arc<AtomicU32>, tx: Sender<Ev>, ctx: Context) {
    std::thread::spawn(move || {
        let result = (|| -> Result<(), Box<dyn Error>> {
            let path = std::env::temp_dir().join("dancord-setup.exe"); // always the same name: each update replaces the last one's installer
            let mut body = ureq::get(&r.url).header("User-Agent", "dancord").call()?.into_body().into_reader().take(r.size + 1);
            let mut file = BufWriter::with_capacity(256 * 1024, std::fs::File::create(&path)?);
            let (mut hash, mut got, mut buf) = (Sha256::new(), 0u64, vec![0u8; 64 * 1024]);
            let (mut last_pct, mut last_paint) = (u32::MAX, Instant::now() - Duration::from_secs(1));
            loop {
                let n = body.read(&mut buf)?;
                if n == 0 { break; }
                file.write_all(&buf[..n])?;
                hash.update(&buf[..n]);
                got += n as u64;
                // Only repaint when the displayed percentage changes (and throttled): calling request_repaint
                // on every socket read floods the Windows/winit event queue with thousands of wakeups.
                let pct = (got * 100 / r.size.max(1)).min(100) as u32;
                if pct != last_pct && (pct == 100 || last_paint.elapsed() >= Duration::from_millis(50)) {
                    last_pct = pct;
                    last_paint = Instant::now();
                    progress.store(pct, Ordering::Relaxed);
                    ctx.request_repaint();
                }
            }
            file.flush()?;
            drop(file);
            drop(body);
            drop(buf);
            let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
            if got != r.size || r.sha256.as_ref().is_some_and(|h| *h != hex) {
                let _ = std::fs::remove_file(&path);
                return Err("the download was damaged, try again".into());
            }
            std::process::Command::new(&path).args(["/SILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/CLOSEAPPLICATIONS"]).spawn()?;
            crate::QUITTING.store(true, Ordering::Relaxed); // really quit, not to the tray
            ctx.send_viewport_cmd(ViewportCommand::Close); // let go of dancord.exe so it can be replaced
            ctx.request_repaint();
            Ok(())
        })();
        if let Err(e) = result {
            progress.store(FAILED, Ordering::Relaxed);
            let _ = tx.send(Ev::Status(format!("Update failed: {e}")));
            ctx.request_repaint();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn finds_newer_installers_only() {
        assert!(parse("v1.10.0") > parse("1.9.3"));
        assert_eq!(parse("1.0"), None);
        let release = |tag: &str, url: &str| json!({"tag_name": tag, "assets": [
            {"name": "notes.txt", "browser_download_url": format!("{DOWNLOADS}{tag}/notes.txt"), "size": 1},
            {"name": format!("dancord-{tag}-setup.exe"), "browser_download_url": url, "size": 22, "digest": "sha256:AB12"}]});
        let ok = format!("{DOWNLOADS}v1.1.0/dancord-v1.1.0-setup.exe");
        let r = newer(&release("v1.1.0", &ok), "1.0.1").unwrap();
        assert_eq!((r.version.as_str(), r.url.as_str(), r.size, r.sha256.as_deref()), ("1.1.0", ok.as_str(), 22, Some("ab12")));
        assert!(newer(&release("v1.0.1", &ok), "1.0.1").is_none()); // same version
        assert!(newer(&release("v1.0.0", &ok), "1.0.1").is_none()); // older
        assert!(newer(&release("v2.0.0", "https://evil.example/setup.exe"), "1.0.1").is_none()); // not from our releases
    }
}
