//! App settings and the Vencord-style extras (plugins, all off by default). Saved as settings.json next to the token.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;

/// Saved desktop window geometry: normal (unmaximized) size and position in logical points, plus maximized/fullscreen state.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WindowState {
    pub size: Option<[f32; 2]>,
    pub pos: Option<[f32; 2]>,
    pub maximized: bool,
    pub fullscreen: bool,
}

#[derive(Clone, PartialEq)]
pub struct Settings {
    // plugins
    pub message_logger: bool,
    pub view_icons: bool,
    pub show_me_your_name: bool,
    pub fake_nitro: bool,
    pub clear_urls: bool,
    pub platform_indicators: bool,
    pub silent_typing: bool,
    pub pin_dms: bool,
    pub call_timer: bool,
    pub typing_indicator: bool,
    pub anonymise_files: bool,
    pub no_blocked: bool,
    pub relationship_notifier: bool,
    pub member_count: bool,
    // appearance
    pub zoom: f32,
    pub compact: bool,
    pub time_24h: bool,
    // notifications
    pub flash: bool, // flash the taskbar for DMs and mentions while the window is in the background
    pub message_sounds: bool, // a sound for DMs and @mentions (on by default)
    pub keywords: String, // comma-separated words that ping like an @mention (KeywordNotify); empty: off
    pub muted: Vec<String>, // channel and server ids muted from the right-click menu: no sound, flash or badge
    // voice
    pub mic: String,      // device name; empty: the system default
    pub speakers: String,
    pub mic_gate: f32,    // mic level (RMS) that counts as talking
    pub volumes: HashMap<String, f32>, // user id -> how loud we play them in calls (0.5–4.0); missing: 1.0
    pub muted_users: Vec<String>, // people we don't play at all in calls (Discord's local Mute)
    pub input_volume: f32,  // 0.0–2.0, mic loudness
    pub output_volume: f32, // 0.0–2.0, everyone in calls
    pub stream_volume: f32, // 0.0–2.0, the sound of streams we watch
    pub echo_cancellation: bool, // take the speakers' echo out of the mic (on by default, as in Discord)
    pub game_overlay: bool, // who's in the call, over a fullscreen game (on by default, as in Discord)
    pub overlay_pos: u8, // where on the screen: 0-8, rows of three from the top left
    pub close_to_tray: bool, // the window's X keeps Dancord running in the tray (on by default)
    pub pinned_dms: Vec<String>, // channel ids kept at the top of the DMs (PinDMs)
    pub status: String, // online / idle / dnd / invisible, as picked here; empty: whatever Discord has
    pub custom_status: String,
    pub window: WindowState,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { message_logger: false, view_icons: false, show_me_your_name: false, fake_nitro: false, clear_urls: false,
            platform_indicators: false, silent_typing: false, pin_dms: false, call_timer: false, typing_indicator: false, anonymise_files: false, no_blocked: false,
            relationship_notifier: false, member_count: false, keywords: String::new(), pinned_dms: Vec::new(), status: String::new(), custom_status: String::new(), zoom: 1.0, compact: false, time_24h: true, flash: true,
            muted: Vec::new(), mic: String::new(), speakers: String::new(), mic_gate: 0.012, volumes: HashMap::new(),
            muted_users: Vec::new(), input_volume: 1.0, output_volume: 1.0, stream_volume: 1.0, echo_cancellation: true, game_overlay: true, overlay_pos: 0, close_to_tray: true, message_sounds: true,
            window: WindowState::default() }
    }
}

type Flag = fn(&mut Settings) -> &mut bool;

/// (settings.json key, field, name, what it does) for the Plugins page, in display order.
pub const PLUGINS: [(&str, Flag, &str, &str); 14] = [
    ("message_logger", |s| &mut s.message_logger, "MessageLogger", "Keep deleted messages (shown in red) and earlier versions of edited ones."),
    ("view_icons", |s| &mut s.view_icons, "ViewIcons", "Click avatars and banners in profiles, or right-click server icons, to see them full size."),
    ("show_me_your_name", |s| &mut s.show_me_your_name, "ShowMeYourName", "Show the @username next to display names."),
    ("fake_nitro", |s| &mut s.fake_nitro, "FakeNitro", "Use emoji & stickers from all servers (including :shortcodes: and inline links) and stream at 1080p 60fps."),
    ("clear_urls", |s| &mut s.clear_urls, "ClearURLs", "Remove tracking parameters (utm_*, fbclid, si, …) from links you send."),
    ("platform_indicators", |s| &mut s.platform_indicators, "PlatformIndicators", "Show whether people are on desktop, mobile or web."),
    ("silent_typing", |s| &mut s.silent_typing, "SilentTyping", "Don't let others see when you're typing."),
    ("pin_dms", |s| &mut s.pin_dms, "PinDMs", "Right-click a conversation to keep it at the top of your DMs."),
    ("call_timer", |s| &mut s.call_timer, "CallTimer", "Show how long you've been in a call."),
    ("typing_indicator", |s| &mut s.typing_indicator, "TypingIndicator", "Show in the channel list where someone is typing."),
    ("anonymise_files", |s| &mut s.anonymise_files, "AnonymiseFileNames", "Give files you send random names."),
    ("no_blocked", |s| &mut s.no_blocked, "NoBlockedMessages", "Hide messages from people you've blocked completely."),
    ("relationship_notifier", |s| &mut s.relationship_notifier, "RelationshipNotifier", "Tell you when a friend removes you, or you're removed from a server."),
    ("member_count", |s| &mut s.member_count, "MemberCount", "Show how many people are online and in the server above the member list."),
];

/// Every on/off setting with its key in settings.json: the plugins plus these.
fn flags() -> impl Iterator<Item = (&'static str, Flag)> {
    const OTHER: [(&str, Flag); 7] = [("game_overlay", |s| &mut s.game_overlay), ("compact", |s| &mut s.compact), ("time_24h", |s| &mut s.time_24h), ("flash", |s| &mut s.flash), ("message_sounds", |s| &mut s.message_sounds),
        ("echo_cancellation", |s| &mut s.echo_cancellation), ("close_to_tray", |s| &mut s.close_to_tray)];
    PLUGINS.into_iter().map(|(key, field, _, _)| (key, field)).chain(OTHER)
}

impl Settings {
    /// Missing or broken entries keep their defaults.
    pub fn load(path: Option<PathBuf>) -> Self {
        let v: Value = path.and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let mut s = Settings::default();
        for (key, field) in flags() { if let Some(b) = v[key].as_bool() { *field(&mut s) = b; } }
        if let Some(z) = v["zoom"].as_f64() { s.zoom = (z as f32).clamp(0.6, 2.0); }
        if let Some(g) = v["mic_gate"].as_f64() { s.mic_gate = (g as f32).clamp(0.0, 0.2); }
        if let Some(p) = v["overlay_pos"].as_u64().filter(|p| *p <= 8 && *p != 4) { s.overlay_pos = p as u8; }
        s.mic = v["mic"].as_str().unwrap_or_default().to_owned();
        s.speakers = v["speakers"].as_str().unwrap_or_default().to_owned();
        for (key, field) in [("keywords", &mut s.keywords), ("status", &mut s.status), ("custom_status", &mut s.custom_status)] { *field = v[key].as_str().unwrap_or_default().to_owned(); }
        s.pinned_dms = v["pinned_dms"].as_array().into_iter().flatten().filter_map(|m| m.as_str().map(str::to_owned)).collect();
        s.muted = v["muted"].as_array().into_iter().flatten().filter_map(|m| m.as_str().map(str::to_owned)).collect();
        s.muted_users = v["muted_users"].as_array().into_iter().flatten().filter_map(|m| m.as_str().map(str::to_owned)).collect();
        for (key, field) in [("input_volume", &mut s.input_volume), ("output_volume", &mut s.output_volume), ("stream_volume", &mut s.stream_volume)] {
            if let Some(g) = v[key].as_f64() { *field = (g as f32).clamp(0.0, 2.0); }
        }
        s.volumes = v["volumes"].as_object().into_iter().flatten().filter_map(|(k, g)| Some((k.clone(), (g.as_f64()? as f32).clamp(0.5, 4.0)))).collect();
        let w = &v["window"];
        if let Some(a) = w["size"].as_array().filter(|a| a.len() == 2)
            && let (Some(width), Some(height)) = (a[0].as_f64(), a[1].as_f64())
        {
            let (width, height) = (width as f32, height as f32);
            if width.is_finite() && height.is_finite() && (200.0..=16384.0).contains(&width) && (200.0..=16384.0).contains(&height) {
                s.window.size = Some([width, height]);
            }
        }
        if let Some(a) = w["pos"].as_array().filter(|a| a.len() == 2)
            && let (Some(x), Some(y)) = (a[0].as_f64(), a[1].as_f64())
        {
            let (x, y) = (x as f32, y as f32);
            if x.is_finite() && y.is_finite() && (-10000.0..=10000.0).contains(&x) && (-10000.0..=10000.0).contains(&y) {
                s.window.pos = Some([x, y]);
            }
        }
        if let Some(m) = w["maximized"].as_bool() { s.window.maximized = m; }
        if let Some(f) = w["fullscreen"].as_bool() { s.window.fullscreen = f; }
        s
    }

    pub fn save(&self, path: Option<PathBuf>) {
        let Some(p) = path else { return };
        let mut copy = self.clone();
        let mut v = json!({"zoom": self.zoom, "mic_gate": self.mic_gate, "mic": self.mic, "speakers": self.speakers, "muted": self.muted, "keywords": self.keywords, "pinned_dms": self.pinned_dms, "status": self.status, "custom_status": self.custom_status, "volumes": self.volumes,
            "muted_users": self.muted_users, "input_volume": self.input_volume, "output_volume": self.output_volume, "stream_volume": self.stream_volume, "overlay_pos": self.overlay_pos,
            "window": {"size": self.window.size, "pos": self.window.pos, "maximized": self.window.maximized, "fullscreen": self.window.fullscreen}});
        for (key, field) in flags() { v[key] = json!(*field(&mut copy)); }
        // written beside it, then swapped in: a crash mid-write would otherwise leave a half file and every setting lost
        let tmp = p.with_extension("json.tmp");
        if let Some(dir) = p.parent().filter(|d| !d.as_os_str().is_empty()) { let _ = std::fs::create_dir_all(dir); }
        let _ = std::fs::write(&tmp, v.to_string()).and_then(|_| std::fs::rename(&tmp, &p));
    }
}

/// KeywordNotify: whether `text` has one of the comma-separated `keywords`, as a whole word in any case.
pub fn has_keyword(text: &str, keywords: &str) -> bool {
    let text = text.to_lowercase();
    keywords.split(',').map(|k| k.trim().to_lowercase()).filter(|k| !k.is_empty()).any(|k| text.match_indices(&k).any(|(at, _)|
        !text[..at].ends_with(char::is_alphanumeric) && !text[at + k.len()..].starts_with(char::is_alphanumeric)))
}

/// AnonymiseFileNames: random letters, keeping the extension (and the prefix that marks a spoiler).
pub fn anonymous_name(name: &str) -> String {
    let random: String = (0..10).map(|_| (b'a' + rand::random::<u8>() % 26) as char).collect();
    // "Letter to Dr. Smith" has no extension
    let ext = name.rsplit_once('.').filter(|(_, e)| (1..=10).contains(&e.len()) && e.bytes().all(|b| b.is_ascii_alphanumeric())).map_or(String::new(), |(_, e)| format!(".{e}"));
    format!("{}{random}{ext}", if name.starts_with("SPOILER_") { "SPOILER_" } else { "" })
}

/// Discord's built-in text commands: `/shrug hi` and friends turn into the text they stand for.
pub fn text_command(text: &str) -> String {
    let (cmd, rest) = text.split_once(' ').unwrap_or((text, ""));
    let rest = rest.trim();
    let after = |face: &str| format!("{rest} {face}").trim_start().to_owned();
    match cmd {
        "/shrug" => after(r"¯\\\_(ツ)\_/¯"),
        "/tableflip" => after("(╯°□°)╯︵ ┻━┻"),
        "/unflip" => after("┬─┬ノ( º \\_ ºノ)"),
        "/me" if !rest.is_empty() => format!("_{rest}_"),
        "/spoiler" if !rest.is_empty() => format!("||{rest}||"),
        _ => text.to_owned(),
    }
}

/// Query parameters that only exist to track clicks.
fn is_tracking(key: &str) -> bool {
    const EXACT: [&str; 14] = ["fbclid", "gclid", "dclid", "msclkid", "igshid", "igsh", "mc_eid", "mc_cid", "yclid", "_hsenc", "_hsmi",
        "ref_src", "ref_url", "si"]; // si: YouTube / Spotify share ids
    key.starts_with("utm_") || EXACT.contains(&key)
}

/// Splits a whitespace-free token into `(leading_punct, http_url, trailing_punct)` if it wraps an http(s) URL.
pub fn peel_url(word: &str) -> Option<(&str, &str, &str)> {
    let lead = word.find("http://").or_else(|| word.find("https://"))?;
    if !word[..lead].bytes().all(|b| matches!(b, b'<' | b'(' | b'[' | b'"' | b'\'')) { return None; }
    let rest = &word[lead..];
    let mut end = rest.len();
    while end > 0 {
        let b = rest.as_bytes()[end - 1];
        let trim = matches!(b, b'>' | b']' | b'"' | b'\'' | b',' | b'.' | b';' | b':' | b'!')
            || (b == b')' && rest[..end - 1].bytes().filter(|&c| c == b'(').count() <= rest[..end - 1].bytes().filter(|&c| c == b')').count());
        if !trim { break; }
        end -= 1;
    }
    let scheme_len = if rest.starts_with("https://") { 8 } else { 7 };
    (end > scheme_len).then(|| (&word[..lead], &rest[..end], &rest[end..]))
}

/// ClearURLs: strips tracking parameters from every http(s) link in `text`, leaving everything else as typed.
pub fn clear_urls(text: &str) -> String {
    text.split_inclusive(char::is_whitespace).map(|word| {
        let (body, ws) = word.split_at(word.trim_end().len());
        let Some((pre, url, post)) = peel_url(body) else { return word.to_owned() };
        let Some((base, rest)) = url.split_once('?') else { return word.to_owned() };
        let (query, frag) = rest.split_once('#').map_or((rest, None), |(q, f)| (q, Some(f)));
        let kept: Vec<&str> = query.split('&').filter(|p| !p.is_empty() && !is_tracking(p.split('=').next().unwrap_or(""))).collect();
        let mut out = format!("{pre}{base}");
        if !kept.is_empty() { out = format!("{out}?{}", kept.join("&")); }
        if let Some(f) = frag { out = format!("{out}#{f}"); }
        format!("{out}{post}{ws}")
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clears_tracking_params() {
        assert_eq!(clear_urls("see https://youtu.be/abc?si=XyZ and https://x.com/a?utm_source=t&id=5#top ok"),
            "see https://youtu.be/abc and https://x.com/a?id=5#top ok");
        assert_eq!(clear_urls("https://a.com/?fbclid=1"), "https://a.com/");
        assert_eq!(clear_urls("no links? here=1 &utm_x=2"), "no links? here=1 &utm_x=2");
        assert_eq!(clear_urls("https://a.com/?q=1\nnext"), "https://a.com/?q=1\nnext");
        assert_eq!(clear_urls("(see https://youtu.be/abc?si=XyZ) and <https://x.com/?utm_medium=s>."),
            "(see https://youtu.be/abc) and <https://x.com/>.");
        assert_eq!(peel_url("https://en.wikipedia.org/wiki/Rust_(lang)"), Some(("", "https://en.wikipedia.org/wiki/Rust_(lang)", "")));
    }

    #[test]
    fn small_plugins() {
        assert!(has_keyword("Is Dancord out?", "foo, dancord") && has_keyword("new-release!", "release"));
        assert!(!has_keyword("category", "cat") && !has_keyword("anything", "") && !has_keyword("anything", " , "));
        assert_eq!(anonymous_name("Letter to Dr. John Smith").len(), 10);
        let n = anonymous_name("SPOILER_holiday in Oslo.final.png");
        assert!(n.starts_with("SPOILER_") && n.ends_with(".png") && !n.contains("Oslo") && n.len() == 22, "{n}");
        assert_eq!(anonymous_name("README").len(), 10);
        assert_eq!(text_command("/shrug oh well"), r"oh well ¯\\\_(ツ)\_/¯");
        assert_eq!(text_command("/spoiler it was him"), "||it was him||");
        for t in ["/me", "/unknown x", "hi /shrug", ""] { assert_eq!(text_command(t), t); }
    }

    #[test]
    fn settings_round_trip() {
        let p = std::env::temp_dir().join(format!("dancord-settings-test-{}.json", std::process::id()));
        let s = Settings { fake_nitro: true, clear_urls: true, pin_dms: true, pinned_dms: vec!["9".into()], keywords: "dancord".into(), status: "dnd".into(), custom_status: "busy".into(), zoom: 1.25, time_24h: false, mic: "USB Mic".into(),
            volumes: HashMap::from([("42".into(), 2.5)]), muted_users: vec!["7".into()], output_volume: 1.5, stream_volume: 0.4,
            echo_cancellation: false, overlay_pos: 8, window: WindowState { size: Some([1280.0, 820.0]), pos: Some([-120.0, 64.0]), maximized: true, fullscreen: false },
            ..Default::default() };
        s.save(Some(p.clone()));
        assert!(Settings::load(Some(p.clone())) == s);
        // Bogus minimized/corrupt coordinates are ignored on load.
        let _ = std::fs::write(&p, r#"{"overlay_pos":40,"window":{"size":[50,50],"pos":[-32000,-32000],"fullscreen":true}}"#);
        let loaded = Settings::load(Some(p.clone()));
        assert_eq!(loaded.window, WindowState { size: None, pos: None, maximized: false, fullscreen: true });
        assert_eq!(loaded.overlay_pos, 0);
        let _ = std::fs::remove_file(p);
    }
}
