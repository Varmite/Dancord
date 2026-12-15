
mod auth;
mod call;
mod dave;
mod encode;
#[cfg(windows)]
mod loopback;
#[cfg(windows)]
mod tray;
mod discord;
mod logo;
mod markdown;
mod plugins;
mod shortcodes;
mod sound;
mod update;
mod video;
mod voice;

use discord::{Ev, Guild, Media, Msg, Seg};
use sound::Sfx;
use eframe::egui::{self, Align2, CentralPanel, Color32, CornerRadius, FontId, Frame, Key, Margin, Modifiers, Panel, Rect, RichText,
    ScrollArea, Sense, Shadow, Stroke, TextEdit, TextStyle, UiBuilder, Vec2, vec2};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

#[cfg(windows)]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

const MAX_MSGS: usize = 200; // per channel, keeps memory flat in busy channels

fn data_dir() -> Option<PathBuf> {
    if cfg!(test) { return None; } // headless tests never touch the user's real %APPDATA%\dancord files
    let base = std::env::var_os("APPDATA").or(std::env::var_os("XDG_CONFIG_HOME")).map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("dancord"))
}

/// Status lines also go to dancord.log next to the token, so failures can be diagnosed after the fact.
fn log(line: &str) {
    use std::io::Write;
    let Some(dir) = data_dir() else { return };
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("dancord.log")) {
        let _ = writeln!(f, "{} {line}", chrono::Local::now().format("%F %T"));
    }
}

fn settings_path() -> Option<PathBuf> {
    Some(data_dir()?.join("settings.json"))
}

/// The last READY, shown at launch while Discord prepares a fresh one. Holds the same account data as the token beside it.
fn ready_path() -> Option<PathBuf> {
    Some(data_dir()?.join("ready.json"))
}

/// The call we were in before updating or restarting, so we can offer to reconnect if it's still ongoing.
fn last_call_path() -> Option<PathBuf> {
    Some(data_dir()?.join("last_call.json"))
}

fn save_last_call(path: Option<PathBuf>, guild: Option<&str>, channel: &str) {
    let Some(p) = path else { return };
    if let Some(dir) = p.parent() { let _ = std::fs::create_dir_all(dir); }
    let body = serde_json::json!({"guild": guild, "channel": channel}).to_string();
    let _ = std::fs::write(p, body);
}

fn clear_last_call(path: Option<PathBuf>) {
    if let Some(p) = path { let _ = std::fs::remove_file(p); }
}

/// Reads and consumes the saved call from disk so it is only offered once on the next launch.
fn take_last_call(path: Option<PathBuf>) -> Option<(Option<String>, String)> {
    let p = path?;
    let raw = std::fs::read_to_string(&p).ok()?;
    let _ = std::fs::remove_file(&p);
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let channel = v["channel"].as_str().filter(|s| !s.is_empty())?.to_owned();
    let guild = v["guild"].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    Some((guild, channel))
}

/// Forgets this login on disk: the token and the cached account data.
fn forget_login() {
    for p in [token_path(), ready_path(), last_call_path()].into_iter().flatten() { let _ = std::fs::remove_file(p); }
}

fn token_path() -> Option<PathBuf> {
    Some(data_dir()?.join("token"))
}

#[derive(Clone, Copy, PartialEq)]
enum Picker { Emoji, Sticker, Gif }

/// The phone layout's screens, one at a time (the desktop shows them side by side): the server rail with its channel
/// list, a chat, and its member list. Back (key, arrow, or a swipe right) walks back along them; a swipe left, forward.
#[derive(Clone, Copy, PartialEq)]
enum Pane { List, Chat, Members }

/// What a finger is doing, for the phone layout: when it went down and where (None: not down), whether it moved
/// (scrolling: no long-press then), whether holding it already made a long-press, and the latest sideways swipe (its
/// distance in points: + right, - left), not yet acted on.
#[derive(Default)]
struct Touch { down: Option<(std::time::Instant, egui::Pos2)>, moved: bool, held: bool, swipe: Option<f32> }

struct App {
    ctx: egui::Context,
    tx: Sender<Ev>,
    rx: Receiver<Ev>,
    token: Option<String>,
    token_input: String,
    me: String,
    me_avatar: String,
    me_id: String,
    presence: HashMap<String, discord::Presence>, // by user id
    nitro: bool,
    settings: plugins::Settings,
    show_settings: bool,
    show_members: bool, // the member list on the right (group DMs and servers)
    collapsed: HashSet<String>, // server categories folded shut in the channel list: "guild id/category name"
    pane: Pane, // the phone layout: which of its screens shows
    touch: Touch, // the phone layout: a finger held still (long-press) or swept sideways (swipe)
    member_lists: HashMap<String, Vec<discord::ListItem>>, // server id -> its member list, as far as Discord has sent it
    relationships: HashMap<String, u8>, // user id -> discord::FRIEND / INCOMING / OUTGOING (2: blocked)
    friends_tab: usize,                 // the Friends page: Online, All, Pending, Add Friend
    friend_name: String,                // the Add Friend box
    friend_result: Option<Result<String, String>>, // how the last request went
    unfriend: Option<String>,           // whose Remove was clicked once: a second click removes
    update: Option<update::Release>, // a newer version to offer
    updating: Option<Arc<std::sync::atomic::AtomicU32>>, // its download progress, 0–100 (update::FAILED: try again)
    update_note: Option<String>, // what Check for Updates found
    camera_sent: bool, // Discord has been told our camera is on (self_video)
    tile_tex: HashMap<u64, egui::TextureHandle>, // camera pictures in the video window, by user
    go_live: Option<GoLive>, // the Go Live picker, while open
    share: call::Share,     // what we stream, from it
    viewer: Option<(String, String)>, // in-app image viewer: (picture URL, link for "open in browser")
    // calls
    gw: Option<Sender<String>>,                // raw payloads for the main gateway
    gw_done: Option<Receiver<()>>,             // closes when the gateway thread finishes shutting down
    users: HashMap<String, (String, String)>,  // user id -> (name, avatar), to show people in calls
    usernames: HashMap<String, String>,        // user id -> Discord @username handle, for @username mentions
    in_voice: HashMap<String, Vec<String>>,    // channel id -> user ids in its call
    joining: Option<(Option<String>, String)>, // (guild, channel) of the call we are in or joining
    reconnect: Option<(Option<String>, String)>, // call left by an update or PC restart, offered if still ongoing
    voice_session: Option<String>,
    voice_server: Option<(String, String, String)>, // (token, endpoint, server id)
    ring_on_join: bool,
    self_mute: bool,
    self_deaf: bool,
    call: Option<call::Call>,
    incoming: Option<String>,                  // DM channel whose call is ringing us
    voice_flags: HashMap<String, discord::VoiceFlags>, // user id -> muted / deafened / streaming
    sharing: Option<StreamConn>,               // our Go Live stream
    watching: Option<StreamConn>,              // someone's stream we watch
    pending_watch: Option<String>,             // stream key to watch once we've joined its call
    stream_frame: Arc<std::sync::Mutex<Option<egui::ColorImage>>>, // latest decoded frame of the watched stream
    stream_tex: Option<egui::TextureHandle>,
    // messages
    reply_to: Option<(String, String, bool)>,              // (message id, author, ping them) the next message answers
    more: More,
    editing: HashMap<String, Edit>,                        // channel id -> our message being edited there, in place
    delete_box: Option<(String, String)>,                  // (channel, message): "are you sure?", after an edit that left nothing
    typing: HashMap<String, HashMap<String, std::time::Instant>>, // channel -> who is typing, since when
    typing_sent: std::time::Instant,
    history_done: std::collections::HashSet<String>,       // channels scrolled back to their start
    scrolled_back: HashSet<String>,                        // channels with older history loaded: not trimmed to MAX_MSGS
    loading_older: Option<String>,
    menu: Option<MsgMenu>,
    profile: Option<(String, Option<discord::Profile>)>, // open profile card: (user id, loaded data)
    settings_tab: usize,
    devices: Option<(Vec<String>, Vec<String>)>,         // (mics, speakers), listed when the Voice tab opens
    zoom_draft: Option<f32>,                             // zoom slider value while it is being dragged
    dm_filter: String,
    status: String,
    guilds: Vec<Guild>,
    guild: usize,
    channel: Option<String>,
    msgs: HashMap<String, Vec<Msg>>,
    input: String,
    picker: Option<Picker>,
    pins: Option<(String, Option<Result<Vec<discord::Msg>, String>>)>, // the pins popup: (channel, its pins or the error; None while loading)
    invites: HashMap<String, Option<Result<discord::Invite, String>>>, // invite cards by code: None while it loads
    joining_invites: HashSet<String>, // invites being joined right now (their button says so)
    join_box: Option<String>, // the Join a Server dialog, with what's typed into it
    go_to: Option<String>, // a server just joined: opened as soon as Discord sends it
    tray: Option<Box<dyn std::any::Any>>, // the tray icon (Windows), kept alive while the app runs
    rang: bool, // an incoming call was ringing last pass: one appearing brings a hidden window back
    suggest_pick: usize, // which :name: or @user suggestion is highlighted (up and down change it)
    suggest_hidden: String, // the text Escape hid the suggestions for: they return once it changes
    picker_edit: bool, // the emoji picker was opened from the edit box, so it fills that one
    gif_query: String,
    gifs: Vec<discord::Gif>,
    playing: Option<voice::Playing>,
    uploads: Vec<discord::Upload>, // files being sent, for their progress bars
    overlay: (std::time::Instant, Option<[i32; 4]>), // when we last looked for a fullscreen game, and its screen (in pixels)
    overlay_failed: bool, // drawing the game overlay failed once: off until Dancord restarts
    video: Option<video::Video>, // the one video playing in place
    video_volume: f32,           // remembered volume for inline/fullscreen video playback (0.0–1.0)
    video_prev_volume: f32,      // volume before muting
    video_fullscreen: Option<bool>, // Some(was_os_fullscreen) while the video player is fullscreen
    video_vol_drag: bool,        // keep inline controls visible while dragging the volume slider
    sounds: sound::Sounds,
    last_channel: HashMap<String, String>, // guild id -> the channel last open there, reopened when you come back
    unread: HashSet<String>,         // channels with messages you haven't seen (since launch)
    mentions: HashMap<String, u32>,  // channel id -> DMs and @mentions waiting there: the red badges
    ctx_menu: Option<CtxMenu>,       // the right-click menu open on a server, channel, DM or person
    paste_down: bool, // Ctrl+V held last frame (Windows): its press is when copied files are pasted
    staged: HashMap<String, Vec<PathBuf>>, // channel id -> files waiting above the message box, sent with the next Enter
    too_big: bool, // an upload was over the size limit: the pop-up saying so is open
    msg_heights: HashMap<String, (f32, f32)>, // message id -> (width, height) last drawn: off-screen ones are skipped
    invited: HashSet<String>, // friends already sent the open invite box's link
    invite_box: Option<(String, Option<Result<String, String>>)>, // Invite People: (server id, its link; None while it's made)
    server_settings: Option<ServerSettings>, // the Server Settings dialog
    // login screen
    email: String,
    password: String,
    mfa_ticket: Option<String>,
    mfa_code: String,
    qr: Option<(usize, Vec<bool>)>,
    qr_user: String,
    qr_stop: Arc<AtomicBool>,
    logo: egui::TextureHandle,
    images: Arc<ImageCache>,
}

/// The state of features that all start out empty.
#[derive(Default)]
struct More {
    search: Option<Search>,          // the search popup, while open
    switcher: Option<Switcher>,      // the Ctrl+K dialog, while open
    jump: Option<(String, Option<std::time::Instant>)>, // a message to scroll to, then lit up for a moment: (its id, since when it's in view)
    asks: u64,                       // searches sent so far, to number them
    unloaded: HashSet<String>,       // channels opened by a jump, whose latest messages were never loaded
    presence: Arc<std::sync::Mutex<String>>, // the status picked here as a gateway command, for starting sessions with; empty: none
    old_view: HashSet<String>,       // channels showing messages around an old one, not the latest: new ones aren't added
    drafts: HashMap<String, String>, // channel id -> what was being typed there
    draft_of: String,                // the channel the message box's text belongs to
    call_since: Option<std::time::Instant>, // when we got into the call (CallTimer)
    notices: Vec<String>,            // lines across the top until dismissed (RelationshipNotifier)
    expected: HashSet<String>,       // people and servers we're leaving ourselves: no notice about those
    member_counts: HashMap<String, (u64, u64)>, // server id -> (online, members)
    ghosts: HashMap<&'static str, Ghost>, // what each open popup or dialog last drew, to fade it out once it closes
    fresh: Option<(String, f64)>,    // the newest message and when it came: it fades in
    end: Option<(String, String, f32)>, // (channel, its newest message, how far it was scrolled) when the chat was last drawn
    pressed: Option<egui::Id>,       // the button held down, or springing back
    shown: Option<Screen>,           // the phone layout: the screen last drawn,
    left: Option<Screen>,            // and the one it's moving away from
}

struct Ghost {
    shapes: egui::layers::PaintList,
    from: Option<egui::Pos2>, // where the pointer was when it opened: it grows out of there and goes back
    open: bool,
}

/// The search popup: where it looks, what's typed, and what was found.
struct Search {
    guild: Option<String>, // the whole server; None: just this DM
    channel: String,       // where it was opened
    text: String,
    asked: String,         // the parameters last sent; empty: nothing yet
    loading: Option<u64>,  // the request whose answer we're waiting for
    focused: bool,         // its box was given the focus, on opening
    found: Option<Result<(u64, Vec<Msg>), String>>, // (how many in all, those loaded); None: waiting
}

/// The quick switcher (Ctrl+K): type a name, Enter goes there. Forward uses it to pick where to.
#[derive(Default)]
struct Switcher {
    text: String,
    list: Option<Vec<(String, String, String)>>, // what matches the text; kept while it's the same, so a new message can't move what's picked
    pick: usize,
    forward: Option<(String, String)>, // (channel, message) being forwarded
}

impl App {
    fn new(ctx: egui::Context) -> Self {
        apply_theme(&ctx);
        install_fonts(&ctx);
        egui_extras::install_image_loaders(&ctx); // fetches, decodes (PNG/JPEG/WebP/animated GIF) and caches image URLs
        ctx.add_bytes_loader(Arc::new(HttpImages::new())); // tried first: egui's own opens a connection and a thread per picture
        let images = Arc::new(ImageCache::default());
        ctx.add_texture_loader(images.clone()); // tried first: evicts what isn't on screen, so RAM doesn't grow forever
        let (tx, rx) = channel();
        let token = std::env::var("DISCORD_TOKEN").ok()
            .or_else(|| std::fs::read_to_string(token_path()?).ok())
            .map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
        let mut app = App { ctx: ctx.clone(), tx, rx, token: None, token_input: String::new(), me: String::new(), me_avatar: String::new(), me_id: String::new(), presence: HashMap::new(), nitro: false,
            settings: plugins::Settings::load(settings_path()), show_settings: false, show_members: true, collapsed: HashSet::new(), pane: Pane::List, touch: Touch::default(), member_lists: HashMap::new(), relationships: HashMap::new(), friends_tab: 0, friend_name: String::new(), friend_result: None, unfriend: None, update: None, updating: None, update_note: None, camera_sent: false, tile_tex: HashMap::new(), go_live: None, share: Default::default(), viewer: None, status: String::new(),
            gw: None, gw_done: None, users: HashMap::new(), usernames: HashMap::new(), in_voice: HashMap::new(), joining: None, reconnect: None, voice_session: None, voice_server: None,
            ring_on_join: false, self_mute: false, self_deaf: false, call: None, incoming: None, voice_flags: HashMap::new(), sharing: None, watching: None, pending_watch: None,
            stream_frame: Arc::default(), stream_tex: None, reply_to: None, more: More::default(), editing: HashMap::new(), delete_box: None, typing: HashMap::new(),
            typing_sent: std::time::Instant::now() - Duration::from_secs(60), history_done: Default::default(), scrolled_back: HashSet::new(), loading_older: None, menu: None, profile: None, settings_tab: 0, devices: None, zoom_draft: None, dm_filter: String::new(),
            guilds: Vec::new(), guild: 0, channel: None, msgs: HashMap::new(), input: String::new(), picker: None, pins: None, invites: HashMap::new(), joining_invites: HashSet::new(), join_box: None, go_to: None, tray: None, rang: false, suggest_pick: 0, suggest_hidden: String::new(), picker_edit: false, gif_query: String::new(), gifs: Vec::new(), playing: None, uploads: Vec::new(), overlay: (std::time::Instant::now(), None), overlay_failed: false, video: None, video_volume: 1.0, video_prev_volume: 1.0, video_fullscreen: None, video_vol_drag: false, sounds: Default::default(), last_channel: HashMap::new(), unread: HashSet::new(), mentions: HashMap::new(), ctx_menu: None, paste_down: false, staged: HashMap::new(), too_big: false, msg_heights: HashMap::new(), invited: HashSet::new(), invite_box: None, server_settings: None,
            email: String::new(), password: String::new(), mfa_ticket: None, mfa_code: String::new(),
            qr: None, qr_user: String::new(), qr_stop: Arc::default(),
            images, logo: ctx.load_texture("logo", egui::ColorImage::from_rgba_unmultiplied([128, 128], &logo::logo_rgba(128)), Default::default()) };
        ctx.set_zoom_factor(app.settings.zoom);
        match token {
            Some(t) => {
                app.reconnect = take_last_call(last_call_path());
                app.login(t);
            }
            None => app.start_qr(),
        }
        #[cfg(windows)]
        { app.tray = tray::install(&ctx).map(|t| Box::new(t) as Box<dyn std::any::Any>); }
        if cfg!(windows) && !cfg!(debug_assertions) { update::check(false, app.tx.clone(), ctx.clone()); } // installers are Windows-only; dev builds stay put
        app
    }

    fn start_qr(&mut self) {
        self.qr_stop.store(true, Ordering::Relaxed); // stop any previous QR thread
        self.qr_stop = Arc::default();
        self.qr = None;
        self.qr_user.clear();
        let (stop, tx, ctx) = (self.qr_stop.clone(), self.tx.clone(), self.ctx.clone());
        if cfg!(target_os = "android") { return; } // a phone can't scan its own screen: no QR code there, no connection for one
        std::thread::spawn(move || auth::run_qr(stop, tx, ctx));
    }

    fn login(&mut self, token: String) {
        self.qr_stop.store(true, Ordering::Relaxed);
        self.qr = None;
        self.mfa_ticket = None;
        self.password.clear();
        let (tx, ctx, t) = (self.tx.clone(), self.ctx.clone(), token.clone());
        let (cmd_tx, cmd_rx) = channel();
        let (done_tx, done_rx) = channel();
        self.gw = Some(cmd_tx);
        self.gw_done = Some(done_rx);
        self.send_presence(false);
        let presence = self.more.presence.clone();
        std::thread::spawn(move || {
            let _done = done_tx; // dropped on exit so on_exit knows the gateway flushed and closed
            discord::run_gateway(t, tx, ctx, cmd_rx, ready_path(), presence);
        });
        self.token = Some(token);
        self.status = "Connecting…".into();
    }

    fn handle(&mut self, ev: Ev) {
        match ev {
            Ev::Ready { me, me_id, avatar, status, nitro, guilds, presences, live } => {
                log(&format!("Logged in as {me}"));
                let prev_guild = self.guilds.get(self.guild).map(|g| g.id.clone());
                // READY lists everyone online now and no one else: anyone missing went offline meanwhile, so replace, not add
                self.presence = presences.into_iter().collect();
                self.presence.insert(me_id.clone(), discord::Presence { status, ..Default::default() });
                (self.me, self.me_id, self.me_avatar, self.guilds, self.nitro) = (me, me_id, avatar, guilds, nitro);
                match prev_guild.and_then(|id| self.guilds.iter().position(|g| g.id == id)) {
                    Some(i) => {
                        self.guild = i;
                        if self.channel.as_ref().is_some_and(|ch| !self.guilds[i].channels.iter().any(|c| &c.id == ch)) {
                            self.channel = None;
                        }
                    }
                    None => {
                        self.guild = 0;
                        self.channel = None;
                        self.ctx_menu = None;
                    }
                }
                self.status.clear();
                self.send_presence(live && self.settings.status.is_empty()); // one picked here, the session started with
                self.save_token();
                // a fresh READY (e.g. after a reconnect) re-sends who's in which call; drop what went stale meanwhile.
                // Our own call stays, so its people don't all "join" again with a sound.
                let ours = self.joining.as_ref().map(|(_, c)| c.clone());
                self.in_voice.retain(|c, _| Some(c) == ours.as_ref());
                // If we were in a DM call before an update/restart, ask Discord for its current state even if it's past the top 20 DMs.
                if let Some((None, ch)) = self.reconnect.clone() { self.gateway(discord::call_connect_cmd(&ch)); }
            }
            Ev::Presence(id, p) => { self.presence.insert(id, p); }
            Ev::Edit(d) => {
                let (channel_id, id) = (discord::s(&d["channel_id"]), discord::s(&d["id"]));
                let keep = self.settings.message_logger;
                let guilds = &self.guilds;
                if let Some(m) = self.msgs.get_mut(&channel_id).and_then(|l| l.iter_mut().find(|m| m.id == id)) {
                    discord::apply_edit(m, &d, keep, |t| name_channels_in(guilds, t));
                }
            }
            Ev::Edited(d) => {
                let (ch, id) = (discord::s(&d["channel_id"]), discord::s(&d["id"]));
                self.handle(Ev::Edit(d)); // the gateway says so too, but maybe later: the old text mustn't flash by
                if self.editing.get(&ch).is_some_and(|e| e.msg == id) { self.end_edit(&ch); }
                if self.status.starts_with("Edit failed") { self.status.clear(); } // an earlier try
            }
            Ev::Delete { channel_id, id } => {
                if self.editing.get(&channel_id).is_some_and(|e| e.msg == id) { self.end_edit(&channel_id); }
                if let Some(list) = self.msgs.get_mut(&channel_id) {
                    if self.settings.message_logger {
                        if let Some(m) = list.iter_mut().find(|m| m.id == id) { m.deleted = true; }
                    } else {
                        list.retain(|m| m.id != id);
                    }
                }
            }
            Ev::Guild(g) => {
                let id = g.id.clone();
                match self.guilds.iter_mut().find(|x| x.id == g.id) {
                    Some(x) => *x = g,
                    None => self.guilds.push(g),
                }
                if self.guilds.get(self.guild).is_some_and(|x| x.id == id)
                    && self.channel.as_ref().is_some_and(|ch| !self.guilds[self.guild].channels.iter().any(|c| &c.id == ch))
                {
                    self.channel = None;
                }
                if self.go_to.as_ref() == Some(&id) { self.go_to = None; self.open_guild(&id); } // the one just joined
            }
            Ev::GuildUpdate(mut g) => if let Some(existing) = self.guilds.iter_mut().find(|x| x.id == g.id) {
                g.channels = std::mem::take(&mut existing.channels);
                *existing = g;
            },
            Ev::ChannelUpsert { guild_id, mut channel } => match guild_id {
                None => if let Some(dms) = self.guilds.first_mut() {
                    match dms.channels.iter_mut().find(|c| c.id == channel.id) {
                        Some(existing) => *existing = channel,
                        None => dms.channels.insert(0, channel),
                    }
                },
                Some(gid) => if let Some(g) = self.guilds.iter_mut().find(|g| g.id == gid) {
                    match g.channels.iter_mut().find(|c| c.id == channel.id) {
                        Some(existing) => {
                            channel.category = std::mem::take(&mut existing.category);
                            *existing = channel;
                        }
                        None => g.channels.push(channel),
                    }
                },
            },
            Ev::ChannelDelete { guild_id, id } => {
                let target = match guild_id {
                    Some(gid) => self.guilds.iter_mut().find(|g| g.id == gid),
                    None => self.guilds.first_mut(),
                };
                if let Some(g) = target { g.channels.retain(|c| c.id != id); }
                self.mark_read([&id]);
                self.msgs.remove(&id);
                if self.channel.as_ref() == Some(&id) { self.channel = None; }
                if self.joining.as_ref().is_some_and(|(_, c)| *c == id) { self.end_call(); }
            }
            Ev::Invite(code, got) => { self.invites.insert(code, Some(got)); }
            Ev::InviteMade(guild, got) => if let Some((g, link)) = &mut self.invite_box { if *g == guild { *link = Some(got); } },
            Ev::Joined(code, got) => {
                self.joining_invites.remove(&code);
                match got {
                    Ok(id) => {
                        self.join_box = None;
                        // a server: open it once it's here (now, if it already is); a group DM turns up in the DMs
                        if id.is_empty() { self.switch_guild(0); }
                        else if !self.open_guild(&id) { self.go_to = Some(id); }
                    }
                    Err(e) => self.status = format!("Couldn't join: {e}"),
                }
            }
            Ev::GuildGone(id) => if let Some(j) = self.guilds.iter().position(|g| g.id == id && g.id != "@me") {
                if !self.more.expected.remove(&id) && self.settings.relationship_notifier { self.more.notices.push(format!("You're no longer in {}.", self.guilds[j].name)); }
                let chs: Vec<String> = self.guilds[j].channels.iter().map(|c| c.id.clone()).collect();
                self.mark_read(&chs);
                self.member_lists.remove(&id);
                if self.joining.as_ref().is_some_and(|(g, _)| g.as_deref() == Some(id.as_str())) { self.end_call(); }
                self.guilds.remove(j);
                self.ctx_menu = None; // it may point at a server by its place in the list
                if self.guild == j { self.guild = 0; self.channel = None; } // we were in it: back to DMs
                else if self.guild > j { self.guild -= 1; } // the same server, one place up
            },
            Ev::Users(list) => for (id, name, username, avatar) in list {
                if !username.is_empty() { self.usernames.insert(id.clone(), username); }
                self.users.insert(id, (name, avatar));
            },
            Ev::Relationships(list) => self.relationships = list.into_iter().collect(),
            Ev::Relationship { id, kind } => match kind {
                Some(k) => { self.relationships.insert(id, k); }
                None => {
                    let was = self.relationships.remove(&id);
                    // shortcut: only while Dancord runs; compare with the cached READY to also catch what happened before
                    if !self.more.expected.remove(&id) && was == Some(discord::FRIEND) && self.settings.relationship_notifier {
                        self.more.notices.push(format!("{} is no longer your friend.", self.person(&id).0));
                    }
                }
            },
            Ev::FriendRequest(r) => {
                if r.is_ok() { self.friend_name.clear(); }
                self.friend_result = Some(r);
            }
            Ev::VoiceState { user_id, guild_id, channel_id, session_id, flags } => {
                // someone coming into or leaving our call (us included, on joining) gets Discord's join / leave sound
                let ours = self.joining.as_ref().map(|(_, c)| c.clone());
                let was = ours.as_ref().is_some_and(|c| self.in_voice.get(c).is_some_and(|p| p.contains(&user_id)));
                let now = ours.is_some() && channel_id == ours;
                if now && !was { self.sounds.play(Sfx::Join); } else if was && !now && user_id != self.me_id { self.sounds.play(Sfx::Leave); }
                // anyone in our call (us too) going live or stopping, as Discord sounds it
                let streamed = self.voice_flags.get(&user_id).is_some_and(|f| f.streaming);
                if now && was && flags.streaming != streamed { self.sounds.play(if flags.streaming { Sfx::StreamStart } else { Sfx::StreamStop }); }
                for people in self.in_voice.values_mut() { people.retain(|u| *u != user_id); }
                if let Some(ch) = &channel_id { self.in_voice.entry(ch.clone()).or_default().push(user_id.clone()); }
                self.voice_flags.insert(user_id.clone(), flags);
                if user_id == self.me_id {
                    log(&format!("our voice state: guild {guild_id:?} channel {channel_id:?}"));
                    // Switching calls, Discord's word on the call we left can come after we asked for the new one:
                    // a leave before the new channel's state, or from another server, or still placing us in the old channel.
                    if stale_voice_state(self.joining.as_ref(), self.voice_session.is_some(), &guild_id, &channel_id) { return; }
                    match channel_id {
                        Some(_) => {
                            if self.voice_session.is_none() { self.more.call_since = Some(std::time::Instant::now()); }
                            self.voice_session = Some(session_id);
                            self.try_connect();
                            if let Some(key) = self.pending_watch.take() { self.start_watch(key); } // we joined to watch someone
                        }
                        None => {
                            if self.joining.is_some() && !QUITTING.load(Ordering::Relaxed) { clear_last_call(last_call_path()); }
                            self.end_call();
                        } // left (or got moved out / disconnected)
                    }
                }
            }
            Ev::StreamCreate { key, rtc_server_id } => {
                for s in [&mut self.sharing, &mut self.watching].into_iter().flatten().filter(|s| s.key == key) { s.rtc = Some(rtc_server_id.clone()); }
                self.try_streams();
            }
            Ev::StreamServer { key, endpoint, token } => {
                for s in [&mut self.sharing, &mut self.watching].into_iter().flatten().filter(|s| s.key == key) { s.server = Some((endpoint.clone(), token.clone())); }
                self.try_streams();
            }
            Ev::StreamDelete(key) => {
                if self.sharing.as_ref().is_some_and(|s| s.key == key) { self.stop_share(); }
                if self.watching.as_ref().is_some_and(|s| s.key == key) { self.stop_watch(); }
            }
            Ev::VoiceServer { token, endpoint, server_id } => {
                log(&format!("voice server for {server_id}: {endpoint}"));
                // only the call we're joining: its server, or for a DM call the channel
                if self.joining.as_ref().is_some_and(|(g, c)| server_id == *g.as_ref().unwrap_or(c)) {
                    self.voice_server = Some((token, endpoint, server_id));
                    self.try_connect();
                }
            }
            Ev::Call { channel_id, ringing } => {
                let in_it = self.joining.as_ref().is_some_and(|(_, c)| *c == channel_id);
                if ringing.contains(&self.me_id) && !in_it { self.incoming = Some(channel_id); }
                else if self.incoming.as_ref() == Some(&channel_id) { self.incoming = None; }
            }
            Ev::CallEnd(ch) => {
                if self.incoming.as_ref() == Some(&ch) { self.incoming = None; }
                if self.reconnect.as_ref().is_some_and(|(_, c)| c == &ch) { self.reconnect = None; }
                self.in_voice.remove(&ch);
            }
            Ev::Message(mut m) => {
                if !m.username.is_empty() { self.usernames.insert(m.author_id.clone(), m.username.clone()); }
                self.users.insert(m.author_id.clone(), (m.author.clone(), m.avatar.clone()));
                if let Some(t) = self.typing.get_mut(&m.channel_id) { t.remove(&m.author_id); } // they sent it
                self.name_channels(&mut m.content);
                if m.dm { // newest conversation first, sent or received
                    if let Some(dms) = self.guilds.first_mut() && let Some(i) = dms.channels.iter().position(|c| c.id == m.channel_id) { dms.channels[..=i].rotate_right(1); }
                }
                // DMs and @mentions flash the taskbar (in the background), ping, and get a red badge; muted ones stay quiet
                let theirs = m.author_id != self.me_id && !self.is_blocked(&m.author_id);
                let for_me = theirs && (m.dm || m.mentioned.contains(&self.me_id) || plugins::has_keyword(&markdown::plain(&m.content), &self.settings.keywords)) && !self.is_muted(&m.channel_id);
                let dnd = self.presence.get(&self.me_id).is_some_and(|p| p.status == "dnd"); // Do Not Disturb: the badge, quietly
                let looking = self.channel.as_deref() == Some(m.channel_id.as_str()) && self.ctx.input(|i| i.focused) && !self.more.old_view.contains(&m.channel_id);
                if for_me && !dnd && self.settings.flash && !self.ctx.input(|i| i.focused) {
                    self.ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Informational));
                }
                if theirs && !looking && !self.is_muted(&m.channel_id) {
                    self.unread.insert(m.channel_id.clone());
                    if for_me {
                        if self.settings.message_sounds && !dnd { self.sounds.play(if m.dm { Sfx::Message } else { Sfx::Mention }); } // a server @mention gets its own sound
                        *self.mentions.entry(m.channel_id.clone()).or_default() += 1;
                    }
                }
                let trim = !self.scrolled_back.contains(&m.channel_id); // the user asked for that history: keep it
                if let Some(list) = self.msgs.get_mut(&m.channel_id).filter(|_| !self.more.old_view.contains(&m.channel_id)) {
                    list.push(m);
                    // 50 at a time: one out for each one in would hide how far the list moves, and it couldn't glide
                    if trim && list.len() > MAX_MSGS + 50 { list.drain(..list.len() - MAX_MSGS); }
                }
            }
            Ev::History(ch, Err(e)) => { // not loaded after all: opening the channel again tries again
                self.msgs.remove(&ch);
                self.handle(Ev::Status(e));
            }
            Ev::History(ch, Ok(_)) if self.more.old_view.contains(&ch) => {} // jumped further back meanwhile
            Ev::History(ch, Ok(mut list)) => {
                if list.len() < 50 { self.history_done.insert(ch.clone()); }
                self.remember_authors(&list);
                self.name_all(&mut list);
                if let Some(live) = self.msgs.remove(&ch) {
                    for m in live { if !list.iter().any(|x| x.id == m.id) { list.push(m); } }
                }
                self.msgs.insert(ch, list);
            }
            Ev::Around { channel, list: Err(e), .. } => {
                if self.more.unloaded.remove(&channel) { // opened for this: show its latest instead
                    discord::fetch_history(self.token.clone().unwrap_or_default(), channel, self.tx.clone(), self.ctx.clone());
                }
                self.handle(Ev::Status(e));
            }
            Ev::Around { channel, id, list: Ok(mut list) } => {
                let Some(at) = list.iter().position(|m| m.id == id) else { return self.handle(Ev::Around { channel, id, list: Err("That message is gone.".into()) }) };
                self.remember_authors(&list);
                self.name_all(&mut list);
                if list.len() - at > 20 { self.more.old_view.insert(channel.clone()); } // Discord sends about 25 each side: there's more after these
                else { // up to the latest: what arrived meanwhile follows on
                    let last = list.last().map(|m| snowflake(&m.id));
                    list.extend(self.msgs.remove(&channel).into_iter().flatten().filter(|m| Some(snowflake(&m.id)) > last));
                    self.more.old_view.remove(&channel);
                }
                self.scrolled_back.insert(channel.clone());
                self.history_done.remove(&channel);
                self.more.unloaded.remove(&channel);
                self.msgs.insert(channel, list);
                self.more.jump = Some((id, None));
            }
            Ev::Found(ask, got) => {
                let Some(mut s) = self.more.search.take() else { return };
                if s.loading == Some(ask) {
                    s.loading = None;
                    let got = got.map(|(total, mut list)| { self.name_all(&mut list); (total, list) });
                    match (&mut s.found, got) {
                        (Some(Ok((_, have))), Ok((_, more))) => have.extend(more), // the next page
                        (Some(Ok(_)), Err(e)) => self.handle(Ev::Status(format!("Couldn't load more results: {e}"))),
                        (found, got) => *found = Some(got),
                    }
                }
                self.more.search = Some(s);
            }
            Ev::Older(ch, _, Err(e)) => {
                if self.loading_older.as_ref() == Some(&ch) { self.loading_older = None; }
                self.handle(Ev::Status(e));
            }
            Ev::Older(ch, before, Ok(mut list)) => {
                if self.loading_older.as_ref() == Some(&ch) { self.loading_older = None; }
                if self.msgs.get(&ch).and_then(|l| l.first()).is_none_or(|m| m.id != before) { return; } // we jumped elsewhere meanwhile
                self.scrolled_back.insert(ch.clone());
                if list.len() < 50 { self.history_done.insert(ch.clone()); } // reached the channel's first message
                self.remember_authors(&list);
                self.name_all(&mut list);
                if let Some(cur) = self.msgs.get_mut(&ch) {
                    list.append(cur);
                    *cur = list;
                }
            }
            Ev::Profile(p) => {
                if !p.username.is_empty() { self.usernames.insert(p.id.clone(), p.username.clone()); }
                if self.profile.as_ref().is_some_and(|(id, _)| *id == p.id) { self.profile = Some((p.id.clone(), Some(p))); }
            }
            Ev::DmOpened(c) => {
                let id = c.id.clone();
                if let Some(dms) = self.guilds.first_mut() { if !dms.channels.iter().any(|x| x.id == id) { dms.channels.insert(0, c); } }
                self.guild = 0;
                self.open_channel(id);
            }
            Ev::Typing { channel_id, user_id } => { self.typing.entry(channel_id).or_default().insert(user_id, std::time::Instant::now()); }
            Ev::React { channel_id, message_id, user_id, reaction, add } => {
                let mine = user_id == self.me_id;
                if let Some(m) = self.msgs.get_mut(&channel_id).and_then(|l| l.iter_mut().find(|m| m.id == message_id)) {
                    match m.reactions.iter_mut().position(|r| r.key == reaction.key) {
                        Some(i) if add => { m.reactions[i].count += 1; m.reactions[i].me |= mine; }
                        Some(i) => {
                            let r = &mut m.reactions[i];
                            r.count = r.count.saturating_sub(1);
                            if mine { r.me = false; }
                            if r.count == 0 { m.reactions.remove(i); }
                        }
                        None if add => m.reactions.push(discord::Reaction { count: 1, me: mine, ..reaction }),
                        None => {}
                    }
                }
            }
            Ev::Update(r) => self.update = Some(r),
            Ev::UpdateNote(n) => self.update_note = Some(n),
            Ev::Sound(s) => self.sounds.play(s),
            Ev::MemberList { guild_id, ops, counts } => {
                if counts.1 > 0 { self.more.member_counts.insert(guild_id.clone(), counts); }
                let list = self.member_lists.entry(guild_id).or_default();
                discord::apply_list_ops(list, ops);
                for item in list.iter() {
                    if let discord::ListItem::Member { id, name, username, avatar, .. } = item {
                        if !username.is_empty() { self.usernames.insert(id.clone(), username.clone()); }
                        self.users.entry(id.clone()).or_insert_with(|| (name.clone(), avatar.clone()));
                    }
                }
            }
            Ev::Status(s) => { if !s.is_empty() { log(&s); } self.status = s; }
            Ev::UploadFailed { channel, content, files, error } => { // the files (and text) go back above the box, to fix and resend
                log(&format!("Upload failed: {error}"));
                if self.input.is_empty() && self.channel.as_deref() == Some(channel.as_str()) { self.input = content; }
                self.stage(&channel, files);
                if error.contains(discord::TOO_BIG) { self.too_big = true; } else { self.status = format!("Upload failed: {error}"); }
            }
            Ev::Log(s) => log(&s),
            Ev::AuthFailed => {
                self.token = None;
                self.forget_status();
                forget_login();
                self.status = "Login failed: invalid token.".into();
                self.start_qr();
            }
            Ev::Token(t) => { log("Got a token, connecting"); self.login(t); }
            Ev::Mfa(ticket) => { self.mfa_ticket = Some(ticket); self.status.clear(); }
            Ev::Qr(w, dark) => { self.qr = Some((w, dark)); self.qr_user.clear(); }
            Ev::Gifs(g) => self.gifs = g,
            Ev::Pins(ch, mut got) => {
                if let Ok(list) = &mut got { self.name_all(list); }
                if let Some((open, pins)) = &mut self.pins && *open == ch { *pins = Some(got); } // still open on that channel
            }
            Ev::QrUser(u) => { log(&format!("QR scanned by {u}")); self.qr_user = u; }
        }
    }

    fn gateway(&self, payload: String) {
        if let Some(gw) = &self.gw { let _ = gw.send(payload); }
    }

    /// Joins a DM call (`guild` None) or a server voice channel. Rings the others if nobody's in it yet.
    fn join_call(&mut self, guild: Option<String>, channel: String) {
        self.end_call(); // no separate leave: joining the new call moves us out of the old one, as Discord's app does
        self.reconnect = None;
        self.ring_on_join = guild.is_none() && self.in_voice.get(&channel).is_none_or(|p| p.is_empty());
        self.gateway(discord::voice_state_cmd(guild.as_deref(), Some(&channel), self.self_mute, self.self_deaf, false));
        (self.voice_session, self.voice_server, self.incoming) = (None, None, None);
        save_last_call(last_call_path(), guild.as_deref(), &channel);
        self.joining = Some((guild, channel));
    }

    fn leave_call(&mut self) {
        clear_last_call(last_call_path());
        self.disconnect_for_exit();
    }

    /// Leaves the active call on Discord without erasing `last_call.json`, so an update or PC restart can offer Reconnect.
    fn disconnect_for_exit(&mut self) {
        let Some((guild, _)) = self.joining.clone() else { return };
        self.gateway(discord::voice_state_cmd(guild.as_deref(), None, false, false, false));
        self.end_call();
    }

    /// The previous call to offer Reconnect for, only if at least one other person is still in it.
    fn reconnect_target(&self) -> Option<(Option<String>, String)> {
        let (guild, ch) = self.reconnect.as_ref()?;
        let ongoing = self.in_voice.get(ch).is_some_and(|p| p.iter().any(|u| u != &self.me_id));
        let exists = match guild {
            Some(gid) => self.guilds.iter().any(|g| g.id == *gid && g.channels.iter().any(|c| c.id == *ch)),
            None => self.guilds.first().is_some_and(|dms| dms.channels.iter().any(|c| c.id == *ch)),
        };
        (ongoing && exists).then(|| (guild.clone(), ch.clone()))
    }

    fn end_call(&mut self) {
        if self.joining.is_some() { self.sounds.play(Sfx::Disconnect); }
        if let Some(c) = self.call.take() { c.stop.store(true, Ordering::Relaxed); }
        (self.joining, self.voice_session, self.voice_server, self.camera_sent) = (None, None, None, false);
        self.tile_tex.clear();
        self.stop_share();
        self.stop_watch();
    }

    /// Go Live: ask Discord for a stream in the call we're in; it answers with STREAM_CREATE + STREAM_SERVER_UPDATE.
    fn start_share(&mut self) {
        let Some((guild, channel)) = self.joining.clone() else { return };
        let key = discord::stream_key(guild.as_deref(), &channel, &self.me_id);
        for cmd in discord::stream_create_cmds(guild.as_deref(), &channel, &key) { self.gateway(cmd); }
        self.sharing = Some(StreamConn::new(key));
    }

    /// Opens the Go Live picker: the displays and windows there are right now.
    fn open_picker(&mut self) {
        #[cfg(target_os = "android")]
        let (displays, windows) = (vec![(0, "Screen".to_owned())], Vec::new()); // (sharing comes later: see call.rs)
        #[cfg(not(target_os = "android"))]
        let (displays, windows) = Self::shareable();
        let share = call::Share { source: call::Source::Display(displays[0].0), hd: self.nitro || self.settings.fake_nitro, audio: true };
        self.go_live = Some(GoLive { share, displays, windows });
    }

    /// The displays (id, name) and windows there are right now, for the Go Live picker; always at least one display.
    #[cfg(not(target_os = "android"))]
    fn shareable() -> (Vec<(u32, String)>, Vec<call::Source>) {
        let mut displays: Vec<(u32, String)> = xcap::Monitor::all().unwrap_or_default().iter().filter_map(|m| {
            let (w, h) = (m.width().ok()?, m.height().ok()?);
            Some((m.id().ok()?, format!("{}{} ({w}×{h})", m.friendly_name().or_else(|_| m.name()).unwrap_or_default(), if m.is_primary().unwrap_or(false) { ", main" } else { "" })))
        }).collect();
        if displays.is_empty() { displays.push((0, "Main screen".into())); }
        let me = std::process::id();
        let windows = xcap::Window::all().unwrap_or_default().iter().filter_map(|w| {
            let (title, pid) = (w.title().ok()?, w.pid().ok()?);
            let real = !title.trim().is_empty() && pid != me && !w.is_minimized().unwrap_or(true) && w.width().unwrap_or(0) > 100 && w.height().unwrap_or(0) > 100;
            if !real { return None; }
            Some(call::Source::Window { id: w.id().ok()?, pid, title })
        }).collect();
        (displays, windows)
    }

    /// The Go Live picker: a display or a window, the quality, and whether its sound goes too.
    fn go_live_ui(&mut self) {
        let Some(p) = &mut self.go_live else { return };
        let (ctx, mut go, mut open) = (self.ctx.clone(), false, true);
        egui::Window::new("Share your screen").id(egui::Id::unique("go-live")).fade_in(false).open(&mut open).collapsible(false).resizable(false).default_width(420.0)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO).frame(Frame::new().fill(RAIL).corner_radius(10).inner_margin(16)).show(&ctx, |ui| {
                field_label(ui, "SCREENS");
                for (id, name) in &p.displays {
                    let pick = call::Source::Display(*id);
                    if radio_row(ui, p.share.source == pick, name) { p.share.source = pick; }
                }
                ui.add_space(8.0);
                field_label(ui, "APPLICATIONS");
                ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                    if p.windows.is_empty() { ui.label(RichText::new("No windows open.").size(14.0).color(MUTED)); }
                    for w in &p.windows {
                        let call::Source::Window { title, .. } = w else { continue };
                        if radio_row(ui, p.share.source == *w, title) { p.share.source = w.clone(); }
                    }
                });
                ui.add_space(8.0);
                field_label(ui, "STREAM QUALITY");
                if radio_row(ui, !p.share.hd, "720p, 30 frames a second") { p.share.hd = false; }
                if radio_row(ui, p.share.hd, "1080p, 60 frames a second (Nitro)") { p.share.hd = true; }
                if p.share.hd && !self.nitro && !self.settings.fake_nitro {
                    ui.label(RichText::new("Discord only allows 1080p 60 with Nitro: without it, your stream may not show.").size(13.0).color(WARN));
                }
                ui.add_space(6.0);
                switch_row(ui, &mut p.share.audio, "Stream Audio", match p.share.source {
                    call::Source::Display(_) => "Everything your PC plays, except Dancord (so the call isn't sent back).",
                    call::Source::Window { .. } => "Just this app's sound.",
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    go = ui.add(egui::Button::new(RichText::new("Go Live").strong().color(Color32::WHITE)).fill(ACCENT).min_size(vec2(110.0, 36.0))).clicked();
                });
            });
        if go {
            self.share = p.share.clone();
            self.go_live = None;
            self.start_share();
        } else if !open || ctx.input(|i| i.key_pressed(Key::Escape)) { self.go_live = None; }
    }

    fn stop_share(&mut self) {
        if let Some(s) = self.sharing.take() { self.gateway(discord::stream_delete_cmd(&s.key)); s.stop(); }
    }

    /// Watch someone's stream; joins their call first if we're not in it.
    fn watch(&mut self, guild: Option<String>, channel: String, user: &str) {
        let key = discord::stream_key(guild.as_deref(), &channel, user);
        if self.joining.as_ref().is_some_and(|(_, c)| *c == channel) && self.voice_session.is_some() {
            self.start_watch(key);
        } else {
            self.join_call(guild, channel);
            self.pending_watch = Some(key);
        }
    }

    fn start_watch(&mut self, key: String) {
        self.stop_watch();
        self.gateway(discord::stream_watch_cmd(&key));
        *self.stream_frame.lock().unwrap() = None;
        self.watching = Some(StreamConn::new(key));
    }

    fn stop_watch(&mut self) {
        if let Some(s) = self.watching.take() { self.gateway(discord::stream_delete_cmd(&s.key)); s.stop(); }
        self.stream_tex = None;
    }

    /// Connects each Go Live session once Discord has given it a server; it rides on our voice session.
    fn try_streams(&mut self) {
        let Some(session) = self.voice_session.clone() else { return };
        let me = self.me_id.clone();
        let frame = self.stream_frame.clone();
        let share = self.share.clone();
        let deaf = self.self_deaf;
        for (slot, video) in [(&mut self.sharing, call::Video::Send(share)), (&mut self.watching, call::Video::Watch(frame))] {
            let Some(s) = slot.as_mut() else { continue };
            let (Some(rtc), Some((endpoint, token)), None) = (&s.rtc, &s.server, &s.conn) else { continue };
            // a stream's DAVE group is keyed one below its media server id (as Discord's clients do)
            let dave_channel = rtc.parse::<u64>().map_or_else(|_| rtc.clone(), |n| n.saturating_sub(1).to_string());
            let t = call::Target { endpoint: endpoint.clone(), token: token.clone(), session_id: session.clone(), server_id: rtc.clone(),
                user_id: me.clone(), channel_id: dave_channel, mic: String::new(), speakers: self.settings.speakers.clone(), video: Some(video), volumes: HashMap::new(),
                gains: (1.0, self.settings.stream_volume * self.settings.output_volume), echo: false };
            let conn = call::start(t, 0.0, self.tx.clone(), self.ctx.clone());
            conn.deafened.store(deaf, Ordering::Relaxed);
            s.conn = Some(conn);
        }
    }

    /// Video calls: everyone's camera (yours as a small preview, last), in a window shown while any camera is on.
    fn video_ui(&mut self) {
        let Some(c) = &self.call else { return };
        let mut tiles = c.tiles.lock().unwrap();
        tiles.retain(|_, (_, at)| at.elapsed() < Duration::from_secs(3)); // pictures stopped coming: that camera's off
        for (id, (img, _)) in tiles.iter_mut() {
            let Some(img) = img.take() else { continue };
            match self.tile_tex.get_mut(id) {
                Some(t) => t.set(img, Default::default()),
                None => { self.tile_tex.insert(*id, self.ctx.load_texture(format!("camera-{id}"), img, Default::default())); }
            }
        }
        let live: HashSet<u64> = tiles.keys().copied().collect();
        drop(tiles);
        self.tile_tex.retain(|id, _| live.contains(id));
        if self.tile_tex.is_empty() { return; }
        let (ctx, me) = (self.ctx.clone(), self.me_id.parse::<u64>().unwrap_or(0));
        let mut ids: Vec<u64> = self.tile_tex.keys().copied().collect();
        ids.sort_by_key(|&id| (id == me, id));
        egui::Window::new("Video").resizable(true).default_size(vec2(660.0, 420.0)).min_size(vec2(240.0, 180.0))
            .frame(Frame::new().fill(RAIL).corner_radius(10).inner_margin(10)).show(&ctx, |ui| {
                let (area, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
                let sizes: Vec<Vec2> = ids.iter().map(|id| self.tile_tex[id].size_vec2()).collect();
                for (id, pic) in ids.into_iter().zip(tile_grid(area, &sizes)) {
                    egui::Image::new(&self.tile_tex[&id]).corner_radius(8).paint_at(ui, pic);
                    let (name, _) = self.person(&id.to_string());
                    let under = Rect::from_min_size(pic.left_bottom(), vec2(pic.width(), TILE_NAME));
                    // a child of its own: a long name is cut short instead of widening the window
                    let mut ui = ui.new_child(UiBuilder::new().max_rect(under).layout(egui::Layout::left_to_right(egui::Align::Center)));
                    if let Some(f) = self.call_flags(&id.to_string()) { voice_icons(&mut ui, f); }
                    ui.add(egui::Label::new(RichText::new(if id == me { format!("{name} (you)") } else { name }).size(13.0).color(TEXT)).truncate());
                }
            });
        ctx.request_repaint_after(Duration::from_millis(500)); // so a camera that stopped goes away
    }

    /// Someone's stream, in a window. Closing it stops watching.
    fn stream_ui(&mut self) {
        let Some(s) = &self.watching else { return };
        if let Some(img) = self.stream_frame.lock().unwrap().take() {
            match &mut self.stream_tex {
                Some(t) => t.set(img, Default::default()),
                None => self.stream_tex = Some(self.ctx.load_texture("stream", img, Default::default())),
            }
        }
        let who = s.key.rsplit(':').next().and_then(|id| self.users.get(id)).map_or("Stream".into(), |u| format!("{}'s screen", u.0));
        let mut open = true;
        let ctx = self.ctx.clone();
        let mut vol = self.settings.stream_volume;
        // an id of its own, not the title's: the size you gave it stays for the next person's stream
        egui::Window::new(who).id(egui::Id::unique("stream")).open(&mut open).resizable(true).default_size(vec2(854.0, 520.0)).min_size(vec2(240.0, 180.0))
            .frame(Frame::new().fill(RAIL).corner_radius(10).inner_margin(8)).show(&ctx, |ui| {
                ui.horizontal(|ui| { // how loud the stream's sound plays, saved for next time
                    ui.label(RichText::new(if vol == 0.0 { "🔇" } else { "🔊" }).color(CHANNEL)).on_hover_text("Stream volume");
                    ui.add(egui::Slider::new(&mut vol, 0.0..=2.0).show_value(false)).on_hover_text(format!("Stream volume: {:.0}%", vol * 100.0));
                    ui.label(RichText::new(format!("{:.0}%", vol * 100.0)).small().color(MUTED));
                });
                match &self.stream_tex {
                    Some(t) => {
                        let (area, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
                        egui::Image::new(t).paint_at(ui, fit_in(t.size_vec2(), area));
                    }
                    None => { ui.centered_and_justified(|ui| ui.label(RichText::new("Waiting for video…").color(MUTED))); }
                }
            });
        if vol != self.settings.stream_volume {
            self.settings.stream_volume = vol;
            if let Some(c) = self.watching.as_ref().and_then(|w| w.conn.as_ref()) {
                c.output_gain.store((vol * self.settings.output_volume).to_bits(), Ordering::Relaxed);
            }
            self.settings.save(settings_path());
        }
        if !open { self.stop_watch(); }
    }

    /// In a call with a game filling the screen: a see-through, click-through window over it (where, is a setting),
    /// listing who's in the call, who's talking, and who's muted, deafened, live or on camera. Driven from `logic`, so it
    /// works with Dancord in the tray. shortcut: a window on top, not hooked into the game's rendering as Discord's is, so
    /// exclusive fullscreen hides it; hooking means injecting into games, which anti-cheat flags.
    #[cfg(windows)]
    fn game_overlay(&mut self, ctx: &egui::Context) {
        if cfg!(test) { return; }
        let Some((_, channel)) = self.joining.clone().filter(|_| self.settings.game_overlay && !self.overlay_failed) else { self.overlay.1 = None; return };
        if self.overlay.0.elapsed() > Duration::from_secs(1) { // looking costs a few system calls: once a second is plenty
            self.overlay = (std::time::Instant::now(), fullscreen_game());
        }
        let speaking = self.call.as_ref().map(|c| c.speaking.lock().unwrap().clone()).unwrap_or_default();
        let talking = |id: &str| speaking.get(id).is_some_and(|t| t.elapsed() < Duration::from_millis(300));
        // someone starting to talk redraws by itself (see call.rs): this is for them stopping, and to keep looking
        let busy = self.overlay.1.is_some() && speaking.keys().any(|id| talking(id));
        ctx.request_repaint_after(Duration::from_millis(if busy { 300 } else { 1000 }));
        let Some(screen) = self.overlay.1 else { return };
        let ids = self.in_voice.get(&channel).map_or(&[][..], |p| p);
        let people: Vec<OverlayRow> = ids.iter().take(12).map(|id| {
            let (name, pic) = self.person(id);
            OverlayRow { name, pic, flags: self.voice_flags.get(id).copied().unwrap_or_default(), talking: talking(id) }
        }).collect();
        let title = if self.call.as_ref().is_some_and(|c| c.connected.load(Ordering::Relaxed)) { self.channel_name(&channel) } else { "Connecting…".into() };
        let at = self.settings.overlay_pos;
        // a game taking the screen can make the overlay's window fail to open or draw: that must never take Dancord
        // (and the call) down with it, so a failure turns the overlay off until restart, and says so in the log
        let shown = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ctx.show_viewport_immediate(egui::ViewportId::from_hash_of("dancord-overlay"), overlay_window(people.len(), ids.len()), |ui, _| {
                overlay_card(ui, &title, &people, ids.len(), at);
            });
            place_overlay(screen, at);
        }));
        if shown.is_err() {
            self.overlay_failed = true;
            log("game overlay failed to draw over a game (see the panic above): turned off until Dancord restarts");
        }
    }

    /// Starts the voice connection once Discord has told us both our voice session and the server.
    fn try_connect(&mut self) {
        let (Some((_, channel)), Some(session), Some((token, endpoint, server_id))) = (&self.joining, &self.voice_session, &self.voice_server)
        else { return };
        if self.call.is_some() { return; }
        let t = call::Target { endpoint: endpoint.clone(), token: token.clone(), session_id: session.clone(), server_id: server_id.clone(),
            user_id: self.me_id.clone(), channel_id: channel.clone(), mic: self.settings.mic.clone(), speakers: self.settings.speakers.clone(), video: None,
            volumes: self.settings.volumes.keys().chain(&self.settings.muted_users).filter_map(|id| Some((id.parse().ok()?, self.gain_of(id)))).collect(),
            gains: (self.settings.input_volume, self.settings.output_volume), echo: self.settings.echo_cancellation };
        let c = call::start(t, self.settings.mic_gate, self.tx.clone(), self.ctx.clone());
        c.muted.store(self.self_mute, Ordering::Relaxed);
        c.deafened.store(self.self_deaf, Ordering::Relaxed);
        self.call = Some(c);
        if std::mem::take(&mut self.ring_on_join) { discord::ring(self.token.clone().unwrap(), channel.clone()); }
    }

    /// Mute / deafen: stops our audio locally (even before joining or across channel switches) and shows the icon to others.
    fn set_voice_flags(&mut self, mute: bool, deaf: bool) {
        (self.self_mute, self.self_deaf) = (mute, deaf);
        if !self.me_id.is_empty() {
            let f = self.voice_flags.entry(self.me_id.clone()).or_default();
            (f.muted, f.deaf) = (mute, deaf);
        }
        if let Some(c) = &self.call {
            c.muted.store(mute, Ordering::Relaxed);
            c.deafened.store(deaf, Ordering::Relaxed);
        }
        if let Some(w) = self.watching.as_ref().and_then(|w| w.conn.as_ref()) { w.deafened.store(deaf, Ordering::Relaxed); } // a stream's sound too
        if let Some((guild, channel)) = self.joining.clone() {
            self.gateway(discord::voice_state_cmd(guild.as_deref(), Some(&channel), mute, deaf, self.camera_sent));
        }
    }

    fn channel_name(&self, id: &str) -> String {
        self.find_channel(id).unwrap_or_else(|| "Call".into())
    }

    fn find_channel(&self, id: &str) -> Option<String> {
        self.guilds.iter().flat_map(|g| &g.channels).find(|c| c.id == id).map(|c| c.name.clone())
    }

    /// The panel above your name while in a call: who's there (lit up while talking, LIVE when streaming),
    /// mute, deafen, share screen, hang up. Returns the clicks; the caller applies them.
    fn call_panel(&self, ui: &mut egui::Ui) -> CallClicks {
        let mut clicks = CallClicks::default();
        let Some((_, channel)) = self.joining.clone() else { return clicks };
        let connected = self.call.as_ref().is_some_and(|c| c.connected.load(Ordering::Relaxed));
        let (muted, deaf) = (self.self_mute, self.self_deaf);
        let speaking = self.call.as_ref().map(|c| c.speaking.lock().unwrap().clone()).unwrap_or_default();
        Frame::new().fill(PANEL).corner_radius(8).stroke(Stroke::new(1.0, CARD_EDGE)).outer_margin(Margin { left: 8, right: 8, top: 0, bottom: 0 }).inner_margin(10).show(ui, |ui| {
            let mut title = if connected { "Voice Connected".to_owned() } else { "Connecting…".to_owned() };
            if let Some(t) = self.more.call_since.filter(|_| connected && self.settings.call_timer) {
                title = format!("{title} — {}", fmt_secs(t.elapsed().as_secs_f32()));
                ui.ctx().request_repaint_after(Duration::from_secs(1));
            }
            ui.label(RichText::new(title).strong().color(if connected { ONLINE } else { WARN }));
            rich_text(ui, &self.channel_name(&channel), 13.0, false, |t| RichText::new(t).small().color(MUTED));
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0); // talking rings (31 px) round 28 px avatars: keep neighbours clear
                for id in self.in_voice.get(&channel).cloned().unwrap_or_default() {
                    let (name, pic) = self.person(&id);
                    let live = self.voice_flags.get(&id).is_some_and(|f| f.streaming);
                    let tip = if live && id != self.me_id { format!("{name} — click to watch their stream") } else { name.clone() };
                    let r = avatar(ui, &name, &pic, 28.0, None, SIDEBAR).on_hover_text(tip);
                    if let Some(f) = self.voice_flags.get(&id).copied() { voice_badge(ui, r.rect, f, SIDEBAR); }
                    talk_ring(ui, &id, r.rect.center(), 15.5, speaking.get(&id));
                    if live {
                        live_badge(ui, r.rect.center_bottom());
                        if r.clicked() && id != self.me_id { clicks.watch = Some(id.clone()); }
                    }
                    if r.secondary_clicked() { clicks.menu = Some((id.clone(), r.interact_pointer_pos().unwrap_or(r.rect.center()))); }
                }
            });
            ui.horizontal_wrapped(|ui| {
                let toggle = |ui: &mut egui::Ui, on: bool, label: &str| ui.add(egui::Button::new(RichText::new(label).color(if on { DELETED } else { TEXT })).fill(INPUT));
                clicks.mute = toggle(ui, muted, if muted { "Unmute" } else { "Mute" }).clicked();
                clicks.deaf = toggle(ui, deaf, if deaf { "Undeafen" } else { "Deafen" }).clicked();
                let sharing = self.sharing.is_some();
                clicks.share = ui.add_enabled(connected, egui::Button::new(RichText::new(if sharing { "Stop sharing" } else { "Share screen" })
                    .color(if sharing { DELETED } else { TEXT })).fill(INPUT)).on_hover_text("Go Live: stream your main screen to the call").clicked();
                let cam = self.call.as_ref().is_some_and(|c| c.camera.load(Ordering::Relaxed));
                clicks.camera = ui.add_enabled(connected, egui::Button::new(RichText::new(if cam { "Stop video" } else { "Video" })
                    .color(if cam { DELETED } else { TEXT })).fill(INPUT)).on_hover_text("Turn your camera on for the call").clicked();
                clicks.leave = ui.add(egui::Button::new(RichText::new("Leave").strong().color(Color32::WHITE)).fill(Color32::from_rgb(0xd8, 0x3c, 0x3e))).clicked();
            });
            if let Some(s) = &self.sharing {
                let live = s.conn.as_ref().is_some_and(|c| c.connected.load(Ordering::Relaxed));
                ui.label(RichText::new(if live { "● You're live" } else { "Starting your stream…" }).small().color(if live { DELETED } else { WARN }));
            }
        });
        // while a talking ring is lit, keep redrawing so it fades on time; a quiet call costs nothing
        if speaking.values().any(|t| t.elapsed() < Duration::from_millis(400)) { ui.ctx().request_repaint_after(Duration::from_millis(200)); }
        clicks
    }

    /// Discord's rules: unmuting also undeafens; deafening mutes, undeafening unmutes.
    fn apply_call_clicks(&mut self, c: CallClicks) {
        let (muted, deafened) = (self.self_mute, self.self_deaf);
        if c.mute { self.set_voice_flags(!muted, deafened && !muted); self.sounds.play(if muted { Sfx::Unmute } else { Sfx::Mute }); }
        else if c.deaf { self.set_voice_flags(!deafened, !deafened); self.sounds.play(if deafened { Sfx::Undeafen } else { Sfx::Deafen }); }
        if c.share { if self.sharing.is_some() { self.stop_share() } else { self.open_picker() } }
        // the camera button, or the call turning the camera back off (none found): tell Discord either way
        if let Some(call) = &self.call {
            if c.camera { call.camera.store(!call.camera.load(Ordering::Relaxed), Ordering::Relaxed); }
            let on = call.camera.load(Ordering::Relaxed);
            if on != self.camera_sent {
                self.camera_sent = on;
                self.set_voice_flags(self.self_mute, self.self_deaf);
            }
        }
        if let (Some(user), Some((guild, channel))) = (c.watch, self.joining.clone()) { self.watch(guild, channel, &user); }
        if c.leave { self.leave_call(); }
        if let Some((id, pos)) = c.menu { self.ctx_menu = Some(CtxMenu { target: Target::User { id }, pos, confirm: None }); }
    }

    /// Someone's muted / deafened state while they're in a voice channel or call we know of (otherwise nothing to show).
    fn call_flags(&self, id: &str) -> Option<discord::VoiceFlags> {
        self.in_voice.values().any(|p| p.iter().any(|u| u == id)).then(|| self.voice_flags.get(id).copied()).flatten()
    }

    /// How loud we play someone in calls: their User Volume, or nothing if we muted them.
    fn gain_of(&self, id: &str) -> f32 {
        if self.settings.muted_users.iter().any(|m| m == id) { 0.0 } else { self.settings.volumes.get(id).copied().unwrap_or(1.0) }
    }

    /// Pushes someone's volume or mute into the running call (callers save the settings).
    fn apply_gain(&self, id: &str) {
        if let (Some(c), Ok(u)) = (&self.call, id.parse::<u64>()) { c.volumes.lock().unwrap().insert(u, self.gain_of(id)); }
    }

    /// (name, avatar) for a user id, as far as we know them.
    fn person(&self, id: &str) -> (String, String) {
        if id == self.me_id { return (self.me.clone(), self.me_avatar.clone()); }
        self.users.get(id).cloned().unwrap_or_else(|| ("Someone".into(), String::new()))
    }

    fn save_token(&self) {
        // shortcut: token is stored in plain text; move to the OS keyring if this ever ships to others.
        if let (Some(p), Some(t)) = (token_path(), &self.token) {
            if let Some(dir) = p.parent().filter(|d| !d.as_os_str().is_empty()) { let _ = std::fs::create_dir_all(dir); }
            let _ = std::fs::write(&p, t);
        }
    }

    /// What the next message answers, for sending; taken, so it's answered once.
    fn take_reply(&mut self) -> discord::ReplyTo { self.reply_to.take().map(|(id, _, ping)| (id, ping)) }

    fn is_blocked(&self, user: &str) -> bool { self.relationships.get(user) == Some(&discord::BLOCKED) }

    /// The next account to log in here mustn't get this one's status.
    fn forget_status(&mut self) {
        self.settings.status.clear();
        self.settings.custom_status.clear();
        self.settings.save(settings_path());
    }

    /// Shows the status picked here, if one was, and keeps it for the next session; `send`: tells Discord too.
    fn send_presence(&mut self, send: bool) {
        *self.more.presence.lock().unwrap() = if self.settings.status.is_empty() { String::new() } else { discord::presence_cmd(&self.settings.status, &self.settings.custom_status) };
        if self.settings.status.is_empty() && self.settings.custom_status.is_empty() { return; }
        let mine = self.presence.entry(self.me_id.clone()).or_default();
        if !self.settings.status.is_empty() { mine.status = self.settings.status.clone(); }
        mine.activity = self.settings.custom_status.trim().to_owned();
        let cmd = discord::presence_cmd(if mine.status.is_empty() { "online" } else { &mine.status }, &self.settings.custom_status);
        if send { self.gateway(cmd); }
    }

    /// Goes to a channel in whichever server (or the DMs) it's in. False if we don't know it.
    fn go_to_channel(&mut self, id: &str) -> bool {
        let Some(i) = self.guilds.iter().position(|g| g.channels.iter().any(|c| c.id == id && !c.voice)) else { return false };
        self.guild = i;
        self.open_channel(id.to_owned());
        self.pane = Pane::Chat;
        true
    }

    /// Opens a message's channel scrolled to it, loading the messages around it if need be.
    fn jump_to(&mut self, channel: &str, id: &str) {
        if !self.can_open(channel) { return self.handle(Ev::Status("Dancord can't open that channel yet.".into())); }
        if !self.msgs.contains_key(channel) { // opening it then doesn't load the latest ones
            self.msgs.insert(channel.to_owned(), Vec::new());
            self.more.unloaded.insert(channel.to_owned());
        }
        if self.channel.as_deref() != Some(channel) {
            let old = self.more.old_view.remove(channel); // the message may be among the old ones loaded there
            self.go_to_channel(channel);
            if old { self.more.old_view.insert(channel.to_owned()); }
        }
        if self.msgs[channel].iter().any(|m| m.id == id) { self.more.jump = Some((id.to_owned(), None)); }
        else { discord::fetch_around(self.token.clone().unwrap_or_default(), channel.to_owned(), id.to_owned(), self.tx.clone(), self.ctx.clone()); }
    }

    /// A text channel or DM we know; not threads, forums and the chats of voice channels.
    fn can_open(&self, id: &str) -> bool { self.guilds.iter().flat_map(|g| &g.channels).any(|c| c.id == id && !c.voice) }

    /// Links to a channel or message we can see open here instead of in the browser.
    fn open_links_here(&mut self) {
        let mut to = None;
        self.ctx.output_mut(|o| o.commands.retain(|c| {
            let egui::OutputCommand::OpenUrl(u) = c else { return true };
            let Some((ch, msg)) = discord::message_link(&u.url) else { return true };
            if !self.can_open(ch) { return true; }
            to = Some((ch.to_owned(), msg.map(str::to_owned)));
            false
        }));
        match to {
            Some((ch, Some(msg))) => self.jump_to(&ch, &msg),
            Some((ch, None)) => { self.go_to_channel(&ch); }
            None => {}
        }
    }

    fn open_channel(&mut self, id: String) {
        if self.more.draft_of != id { // each channel keeps its own unsent text
            let old = std::mem::replace(&mut self.more.draft_of, id.clone());
            let text = std::mem::replace(&mut self.input, self.more.drafts.remove(&id).unwrap_or_default());
            if !text.is_empty() && !old.is_empty() { self.more.drafts.insert(old, text); }
            self.reply_to = None; // it was for the other channel
        }
        // it shows old messages: back to the latest, unless we come back to one that's being edited there
        if (self.channel.as_ref() == Some(&id) || !self.editing.contains_key(&id)) && self.more.old_view.remove(&id) {
            self.scrolled_back.remove(&id);
            self.history_done.remove(&id);
            self.msgs.remove(&id);
        }
        if !self.msgs.contains_key(&id) {
            self.msgs.insert(id.clone(), Vec::new());
            discord::fetch_history(self.token.clone().unwrap(), id.clone(), self.tx.clone(), self.ctx.clone());
        }
        if self.guild == 0 { self.gateway(discord::call_connect_cmd(&id)); } // learn about a call running there
        else if let Some(g) = self.guilds.get(self.guild).map(|g| g.id.clone()) { // a server channel: who can see it, on the right
            self.member_lists.remove(&g); // each channel has its own list: start this one afresh
            self.gateway(discord::member_list_cmd(&g, &id));
        }
        if let Some(g) = self.guilds.get(self.guild) { self.last_channel.insert(g.id.clone(), id.clone()); }
        self.channel = Some(id);
    }

    /// The server a channel belongs to ("@me" for DMs).
    fn guild_of(&self, channel: &str) -> Option<&str> {
        self.guilds.iter().find(|g| g.channels.iter().any(|c| c.id == channel)).map(|g| g.id.as_str())
    }

    /// Muted from the right-click menu: the channel itself or its whole server.
    fn is_muted(&self, channel: &str) -> bool {
        self.settings.muted.iter().any(|m| m == channel || Some(m.as_str()) == self.guild_of(channel))
    }

    fn toggle_mute(&mut self, id: String) {
        match self.settings.muted.iter().position(|m| *m == id) {
            Some(i) => { self.settings.muted.remove(i); }
            None => self.settings.muted.push(id),
        }
        self.settings.save(settings_path());
    }

    /// Mark as Read: clears the dots and badges of these channels.
    fn mark_read<'a>(&mut self, channels: impl IntoIterator<Item = &'a String>) {
        for c in channels { self.unread.remove(c); self.mentions.remove(c); }
    }

    /// Opens a server (or the DMs, slot 0) at the channel you last had open there, else its first text
    /// channel, like Discord. DMs with nothing opened yet show no chat.
    /// Files waiting above a channel's message box; pictures are read once here so their cards show them from memory.
    fn stage(&mut self, ch: &str, files: Vec<PathBuf>) {
        for p in files.iter().filter(|p| previewable(p)) {
            if let Ok(bytes) = std::fs::read(p) { self.ctx.include_bytes(staged_uri(p), bytes); }
        }
        self.staged.entry(ch.to_owned()).or_default().extend(files);
    }

    /// "Your files are too powerful": an upload went over the account's size limit, as Discord's pop-up says.
    fn too_big_ui(&mut self) {
        if !self.too_big { return }
        let ctx = self.ctx.clone();
        let mut ok = false;
        let modal = dialog("too-big").frame(Frame::new().fill(MAIN).corner_radius(12).inner_margin(20)).show(&ctx, |ui| {
            ui.set_width(400.0_f32.min(ctx.content_rect().width() - 40.0));
            ui.label(RichText::new("Your files are too powerful").size(20.0).strong().color(TEXT));
            ui.add_space(8.0);
            ui.label(RichText::new("The max file size is 10 MB without Nitro. Your files are back above the message box: remove the big ones and send again.").color(CHANNEL));
            ui.add_space(16.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ok = ui.add(egui::Button::new(RichText::new("Okay").strong().color(Color32::WHITE)).fill(ACCENT)).clicked();
            });
        });
        if ok || modal.should_close() { self.too_big = false; }
    }

    /// Delete Message, asked when an edit leaves nothing of it, as in Discord. Enter deletes; Cancel goes back to the edit.
    fn delete_box_ui(&mut self) {
        let Some((ch, id)) = self.delete_box.clone() else { return };
        self.blur_chat();
        let ctx = self.ctx.clone();
        let (mut delete, mut cancel) = (ctx.input(|i| i.key_pressed(Key::Enter)), false);
        let modal = dialog("delete-message").frame(Frame::new().fill(MAIN).corner_radius(12).inner_margin(20)).show(&ctx, |ui| {
            ui.set_width(440.0_f32.min(ctx.content_rect().width() - 40.0));
            ui.label(RichText::new("Delete Message").size(20.0).strong().color(TEXT));
            ui.add_space(8.0);
            ui.label(RichText::new("Are you sure you want to delete this message?").color(CHANNEL));
            if let Some(m) = self.msgs.get(&ch).and_then(|l| l.iter().find(|m| m.id == id)) {
                ui.add_space(12.0);
                Frame::new().stroke(Stroke::new(1.0, LINE)).corner_radius(8).inner_margin(10).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        avatar(ui, &m.author, &m.avatar, 32.0, None, MAIN);
                        rich_text(ui, &m.author, 15.0, false, |t| RichText::new(t).strong().size(15.0).color(TEXT));
                        ui.label(RichText::new(fmt_time(m.when, self.settings.time_24h)).small().color(MUTED));
                    });
                    ScrollArea::vertical().max_height(200.0).show(ui, |ui| message_text(ui, &m.id, &m.content, 15.0, TEXT, self.settings.time_24h, |_| {}));
                });
            }
            ui.add_space(16.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                delete |= ui.add(egui::Button::new(RichText::new("Delete").strong().color(Color32::WHITE)).fill(DELETED)).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if cancel || modal.should_close() {
            self.delete_box = None;
            ctx.memory_mut(|m| m.request_focus(edit_id(&id)));
        } else if delete {
            self.delete_box = None;
            self.end_edit(&ch);
            discord::delete_message(self.token.clone().unwrap_or_default(), ch, id, self.tx.clone(), ctx);
        }
    }

    /// Join a Server: paste an invite (a link, or just its code) and see where it leads before joining, as in Discord.
    fn join_box_ui(&mut self) {
        let Some(mut text) = self.join_box.take() else { return };
        let mut open = true;
        let mut act = None;
        let ctx = self.ctx.clone();
        dialog("join-server").frame(Frame::new().fill(MAIN).corner_radius(12).inner_margin(20)).show(&ctx, |ui| {
            ui.set_width(440.0_f32.min(ctx.content_rect().width() - 40.0));
            ui.label(RichText::new("Join a Server").size(20.0).strong().color(TEXT));
            ui.label(RichText::new("Enter an invite below to join an existing server.").color(MUTED));
            ui.add_space(12.0);
            field_label(ui, "INVITE LINK");
            let r = ui.add(input(&mut text, ui.available_width()).hint_text("discord.gg/abc123, or just abc123"));
            if !r.has_focus() && text.is_empty() { r.request_focus(); }
            // a link, or a bare code (letters, digits and dashes)
            let t = text.trim();
            let code = discord::invite_codes(t).into_iter().next()
                .or_else(|| ((2..=32).contains(&t.len()) && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')).then(|| t.to_owned()));
            if let Some(code) = code {
                ui.add_space(12.0);
                let state = self.invites.get(&code);
                if state.is_none() {
                    self.invites.insert(code.clone(), None);
                    discord::fetch_invite(self.token.clone().unwrap_or_default(), code.clone(), self.tx.clone(), self.ctx.clone());
                }
                let inv = self.invites.get(&code).and_then(|s| s.as_ref());
                let joined = inv.and_then(|r| r.as_ref().ok()).is_some_and(|i| !i.guild_id.is_empty() && self.guilds.iter().any(|g| g.id == i.guild_id));
                act = invite_card(ui, &code, inv, joined, self.joining_invites.contains(&code));
            }
            ui.add_space(14.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| { if ui.button("Cancel").clicked() { open = false; } });
            if ui.input(|i| i.key_pressed(Key::Escape)) { open = false; }
        });
        if open { self.join_box = Some(text); }
        match act {
            Some(Action::Join(code)) => self.join(code),
            Some(Action::GoTo(id)) => { self.join_box = None; self.open_guild(&id); }
            _ => {}
        }
    }

    /// Files copied in Explorer, the moment Ctrl+V goes down. egui-winit swallows Ctrl+V and only passes on
    /// text or a picture, so the key is read from Windows directly.
    fn pasted_files(&mut self) -> Vec<PathBuf> {
        if cfg!(test) || !self.ctx.input(|i| i.focused) { self.paste_down = false; return Vec::new(); }
        #[cfg(windows)] {
            use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_V};
            let down = unsafe { GetKeyState(VK_CONTROL.0 as i32) < 0 && GetKeyState(VK_V.0 as i32) < 0 };
            let pressed = down && !self.paste_down;
            self.paste_down = down;
            if pressed { return arboard::Clipboard::new().and_then(|mut c| c.get().file_list()).unwrap_or_default().into_iter().filter(|p| p.is_file()).collect(); }
        }
        // shortcut: copied files only paste on Windows; Linux needs another way to see Ctrl+V if wanted there
        Vec::new()
    }

    /// Invite People: the invite link made for a server, with a Copy button, as in Discord.
    fn invite_box_ui(&mut self) {
        let Some((guild, link)) = &self.invite_box else { return };
        let server = self.guilds.iter().find(|g| g.id == *guild).map(|g| g.name.clone());
        let group = server.is_none(); // keyed by a group DM's id instead
        let name = server.unwrap_or_else(|| self.channel_name(guild));
        let (link, ctx) = (link.clone(), self.ctx.clone());
        // friends to send it to, by name; a group's own members left out
        let inside: &[String] = self.guilds.first().and_then(|d| d.channels.iter().find(|c| c.id == *guild)).map_or(&[], |c| &c.members);
        let mut friends: Vec<(String, String, String)> = self.relationships.iter().filter(|(id, t)| **t == discord::FRIEND && !inside.contains(id))
            .map(|(id, _)| { let (n, pic) = self.person(id); (id.clone(), n, pic) }).collect();
        friends.sort_by_key(|f| f.1.to_lowercase());
        let mut send_to = None;
        let mut open = true;
        dialog("invite-people").frame(Frame::new().fill(MAIN).corner_radius(12).inner_margin(20)).show(&ctx, |ui| {
            ui.set_width(440.0_f32.min(ctx.content_rect().width() - 40.0));
            ui.label(RichText::new(format!("Invite friends to {name}")).size(20.0).strong().color(TEXT));
            ui.add_space(12.0);
            if let Some(Ok(url)) = &link {
                ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                    if friends.is_empty() { ui.label(RichText::new("No friends to invite.").color(MUTED)); }
                    for (id, n, pic) in &friends {
                        ui.horizontal(|ui| {
                            ui.set_min_height(40.0);
                            avatar(ui, n, pic, 32.0, None, MAIN);
                            rich_text(ui, n, 15.0, false, |t| RichText::new(t).size(15.0).color(TEXT));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let sent = self.invited.contains(id);
                                if ui.add_enabled(!sent, primary(if sent { "Sent" } else { "Invite" }, 70.0)).clicked() { send_to = Some((id.clone(), url.clone())); }
                            });
                        });
                    }
                });
                ui.add_space(12.0);
            }
            field_label(ui, if group { "OR SEND A GROUP INVITE LINK TO A FRIEND" } else { "OR SEND A SERVER INVITE LINK TO A FRIEND" });
            match &link {
                None => { ui.horizontal(|ui| { ui.spinner(); ui.label(RichText::new("Creating an invite…").color(MUTED)); }); }
                Some(Err(e)) => { ui.label(RichText::new(e).color(DELETED)); }
                Some(Ok(url)) => {
                    ui.horizontal(|ui| {
                        let mut shown = url.clone();
                        ui.add(input(&mut shown, (ui.available_width() - 90.0).max(100.0)).interactive(true));
                        let copied = ui.ctx().data(|d| d.get_temp::<String>(egui::Id::unique("invite-copied"))).as_ref() == Some(url);
                        if ui.add(primary(if copied { "Copied" } else { "Copy" }, 80.0)).clicked() {
                            ui.ctx().copy_text(url.clone());
                            ui.ctx().data_mut(|d| d.insert_temp(egui::Id::unique("invite-copied"), url.clone()));
                        }
                    });
                    ui.label(RichText::new(if group { "Your invite link expires in 24 hours." } else { "Your invite link expires in 7 days." }).size(12.0).color(MUTED));
                }
            }
            ui.add_space(14.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| { if ui.button("Close").clicked() { open = false; } });
            if ui.input(|i| i.key_pressed(Key::Escape)) { open = false; }
        });
        if let Some((id, url)) = send_to {
            discord::send_dm(self.token.clone().unwrap_or_default(), id.clone(), url, self.tx.clone(), ctx);
            self.invited.insert(id);
        }
        if !open { self.invite_box = None; self.invited.clear(); }
    }

    /// Server Settings: the server's name (for its owner) and our nickname in it.
    fn server_settings_ui(&mut self) {
        let Some(mut s) = self.server_settings.take() else { return };
        let Some(g) = self.guilds.iter().find(|g| g.id == s.guild) else { return }; // left it meanwhile
        let (owner, old_name, ctx) = (g.owner == self.me_id, g.name.clone(), self.ctx.clone());
        let muted = self.settings.muted.contains(&s.guild);
        let (mut open, mut save, mut reset_nick, mut toggle_mute) = (true, false, false, false);
        dialog("server-settings").frame(Frame::new().fill(MAIN).corner_radius(12).inner_margin(20)).show(&ctx, |ui| {
            ui.set_width(460.0_f32.min(ctx.content_rect().width() - 40.0));
            ui.label(RichText::new("Server Settings").size(20.0).strong().color(TEXT));
            ui.label(RichText::new(&old_name).color(MUTED));
            ui.add_space(14.0);
            field_label(ui, "SERVER NAME");
            if owner {
                if ui.add(input(&mut s.name, ui.available_width())).changed() { s.saved = false; }
            } else {
                ui.label(RichText::new(&old_name).size(15.0).color(TEXT));
                ui.label(RichText::new("Only the server's owner can rename it here.").size(12.0).color(MUTED));
            }
            ui.add_space(12.0);
            field_label(ui, "YOUR NICKNAME IN THIS SERVER");
            ui.horizontal(|ui| {
                if ui.add(input(&mut s.nick, (ui.available_width() - 70.0).max(100.0)).hint_text("Unchanged")).changed() { s.saved = false; }
                if ui.button("Reset").on_hover_text("Go back to your display name").clicked() { reset_nick = true; }
            });
            ui.add_space(16.0);
            divider(ui);
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Mute Server").size(16.0).color(TEXT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| if switch(ui, muted).clicked() { toggle_mute = true; });
            });
            ui.label(RichText::new("No unread dots or sounds from this server.").size(14.0).color(MUTED));
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                field_label(ui, "SERVER ID");
                ui.label(RichText::new(&s.guild).color(TEXT));
                if ui.small_button("Copy").clicked() { ctx.copy_text(s.guild.clone()); }
            });
            ui.add_space(16.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let dirty = (owner && !s.name.trim().is_empty() && s.name.trim() != old_name) || !s.nick.trim().is_empty();
                if ui.add_enabled(dirty, primary("Save Changes", 120.0)).clicked() { save = true; }
                if ui.button("Close").clicked() { open = false; }
                if s.saved { ui.label(RichText::new("Saved").color(Color32::from_rgb(0x23, 0xa5, 0x5a))); }
            });
            if ui.input(|i| i.key_pressed(Key::Escape)) { open = false; }
        });
        let (token, tx) = (self.token.clone().unwrap_or_default(), self.tx.clone());
        if toggle_mute { self.toggle_mute(s.guild.clone()); }
        if reset_nick { discord::set_nick(token.clone(), s.guild.clone(), String::new(), tx.clone(), ctx.clone()); s.nick.clear(); s.saved = true; }
        if save {
            let name = s.name.trim().to_owned();
            if owner && !name.is_empty() && name != old_name {
                discord::rename_guild(token.clone(), s.guild.clone(), name.clone(), tx.clone(), ctx.clone());
                if let Some(g) = self.guilds.iter_mut().find(|g| g.id == s.guild) { g.name = name; } // Discord confirms with GUILD_UPDATE
            }
            let nick = s.nick.trim().to_owned();
            if !nick.is_empty() { discord::set_nick(token, s.guild.clone(), nick, tx, ctx); s.nick.clear(); }
            s.saved = true;
        }
        if open { self.server_settings = Some(s); }
    }

    /// Opens the server with this id, if we're in it (false if not, or not yet).
    fn open_guild(&mut self, id: &str) -> bool {
        let Some(i) = self.guilds.iter().position(|g| g.id == id) else { return false };
        self.switch_guild(i);
        self.pane = Pane::List; // the phone layout: its channel list
        true
    }

    /// Joins by an invite code (its card's button says "Joining…" meanwhile).
    fn join(&mut self, code: String) {
        let Some(token) = self.token.clone() else { return };
        if self.joining_invites.insert(code.clone()) { auth::join_invite(token, code, self.tx.clone(), self.ctx.clone()); }
    }

    fn switch_guild(&mut self, i: usize) {
        if i == self.guild { return; }
        self.guild = i;
        let Some(g) = self.guilds.get(i) else { return };
        let next = self.last_channel.get(&g.id).cloned()
            .or_else(|| (i > 0).then(|| g.channels.iter().find(|c| !c.voice && !c.name.contains("__hidden__")).map(|c| c.id.clone())).flatten());
        match next { Some(id) => self.open_channel(id), None => self.channel = None }
    }

    fn login_ui(&mut self, ui: &mut egui::Ui) {
        self.more.ghosts.clear(); // logging out closed the settings: they mustn't fade out at the next login
        (self.more.shown, self.more.left) = (None, None);
        let enter = |ui: &egui::Ui, r: &egui::Response| r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        CentralPanel::default().frame(Frame::new().fill(RAIL)).show(ui, |ui| {
            // a phone: the form alone, the screen's width (no QR code: a phone can't scan its own screen)
            let narrow = ui.max_rect().width() < 600.0;
            let card = if narrow { ui.max_rect().shrink2(vec2(12.0, 24.0)) } else { Rect::from_center_size(ui.max_rect().center(), vec2(760.0, 460.0)) };
            ui.scope_builder(UiBuilder::new().max_rect(card), |ui| {
                Frame::new().fill(MAIN).corner_radius(14).inner_margin(if narrow { 20 } else { 32 }).shadow(Shadow { offset: [0, 8], blur: 32, spread: 0, color: Color32::from_black_alpha(120) })
                    .show(ui, |ui| ui.horizontal_top(|ui| {
                    let w = if narrow { card.width() - 40.0 } else { 340.0 };
                    ui.vertical(|ui| {
                        ui.set_width(w);
                        ui.horizontal(|ui| {
                            ui.image((self.logo.id(), Vec2::splat(40.0)));
                            ui.vertical(|ui| {
                                ui.label(RichText::new("Welcome back!").size(22.0).strong().color(TEXT));
                                ui.label(RichText::new("Log in to Dancord").color(MUTED));
                            });
                        });
                        ui.add_space(18.0);
                        if let Some(ticket) = self.mfa_ticket.clone() {
                            field_label(ui, "AUTHENTICATOR CODE");
                            let r = ui.add(input(&mut self.mfa_code, w).hint_text("6-digit code"));
                            ui.add_space(12.0);
                            if (ui.add(primary("Verify", w)).clicked() || enter(ui, &r)) && !self.mfa_code.trim().is_empty() {
                                let code = std::mem::take(&mut self.mfa_code).trim().to_owned();
                                auth::login_mfa(ticket, code, self.tx.clone(), self.ctx.clone());
                                self.status = "Checking code…".into();
                            }
                            if ui.link("Back").clicked() { self.mfa_ticket = None; }
                        } else {
                            field_label(ui, "EMAIL OR PHONE");
                            ui.add(input(&mut self.email, w));
                            ui.add_space(8.0);
                            field_label(ui, "PASSWORD");
                            let r = ui.add(input(&mut self.password, w).password(true));
                            ui.add_space(14.0);
                            if (ui.add(primary("Log in", w)).clicked() || enter(ui, &r)) && !self.email.is_empty() && !self.password.is_empty() {
                                let pw = std::mem::take(&mut self.password);
                                auth::login_email(self.email.trim().to_owned(), pw, self.tx.clone(), self.ctx.clone());
                                self.status = "Logging in…".into();
                            }
                        }
                        ui.add_space(14.0);
                        ui.collapsing(RichText::new("Use a token instead").color(MUTED), |ui| {
                            let r = ui.add(input(&mut self.token_input, w - 20.0).password(true).hint_text("Bot tokens start with \"Bot \""));
                            if (ui.button("Log in with token").clicked() || enter(ui, &r)) && !self.token_input.trim().is_empty() {
                                let t = std::mem::take(&mut self.token_input).trim().to_owned();
                                self.login(t);
                            }
                        });
                        if !self.status.is_empty() {
                            ui.add_space(10.0);
                            ui.label(RichText::new(&self.status).color(WARN));
                        }
                    });
                    if narrow { return; }
                    ui.add_space(24.0);
                    ui.separator();
                    ui.add_space(24.0);
                    ui.vertical_centered(|ui| {
                        ui.add_space(8.0);
                        match &self.qr {
                            Some((w, dark)) => draw_qr(ui, *w, dark),
                            None => { ui.add_space(90.0); ui.spinner(); ui.add_space(90.0); }
                        }
                        ui.add_space(16.0);
                        ui.label(RichText::new("Log in with QR code").size(18.0).strong().color(TEXT));
                        let hint = if self.qr.is_none() { "Getting a QR code…".to_owned() }
                            else if self.qr_user.is_empty() { "Scan this with the Discord mobile app to log in instantly.".to_owned() }
                            else { format!("Confirm the login for {} on your phone.", self.qr_user) };
                        ui.label(RichText::new(hint).color(MUTED));
                    });
                }));
            });
        });
    }

    /// The phone layout: back (Android's key or gesture) and swipes move between its screens.
    fn mobile_nav(&mut self, ui: &egui::Ui) {
        let back = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::BrowserBack));
        let swipe = self.touch.swipe.take();
        let (right, left) = (swipe.is_some_and(|x| x > 0.0), swipe.is_some_and(|x| x < 0.0)); // finger toward the right: back
        if back && self.show_settings { self.show_settings = false; return; } // overlays first
        if back && self.profile.is_some() { self.profile = None; return; }
        if back && self.viewer.is_some() { self.viewer = None; return; }
        let chat = self.channel.is_some() || self.guild == 0; // DMs without one open show Friends
        self.pane = match self.pane {
            Pane::Chat if back || right => Pane::List,
            Pane::Chat if left && self.channel.is_some() => Pane::Members,
            Pane::Members if back || right => Pane::Chat,
            Pane::List if left && chat => Pane::Chat,
            p => p,
        };
    }

    fn main_ui(&mut self, ui: &mut egui::Ui) {
        const ME_SPACE: f32 = 72.0; // room under the rail and channel list for the floating user panel
        const HEAD: f32 = 48.0; // header height, the same over the channel list and the chat
        // a phone (or a window as narrow): one screen at a time, as the official mobile app does; else side by side
        let mobile = ui.max_rect().width() < 600.0;
        // not over another dialog: it would hear the keys meant for this one (Enter deletes a message)
        let dialog = self.show_settings || self.delete_box.is_some() || self.too_big || self.join_box.is_some() || self.invite_box.is_some() || self.server_settings.is_some()
            || self.go_live.is_some() || self.video_fullscreen.is_some() || self.viewer.is_some() || self.profile.is_some();
        if !dialog && ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::K)) {
            self.more.switcher = if self.more.switcher.is_some() { None } else { Some(Switcher::default()) };
        }
        self.notices_ui(ui);
        if mobile { self.mobile_nav(ui); } else { self.touch.swipe = None; }
        let (pane, pane_area) = (self.pane, ui.available_rect_before_wrap()); // the screen being drawn: a click may change it below
        let pane_from = ui.painter().add(egui::Shape::Noop);
        if mobile { ui.painter().rect_filled(pane_area, 0.0, MAIN); } // a one-to-one DM has no member list to cover that screen
        let list = !mobile || pane == Pane::List; // the rail and channel list show
        let chat = !mobile || pane == Pane::Chat;
        let mut back_click = false; // the header's back arrow (phone layout)
        let mut switch = None; // a server clicked on the rail
        let mut open = None;
        let rail = if !list { Rect::NOTHING } else { Panel::left("guilds").resizable(false).exact_size(80.0).frame(Frame::new().fill(RAIL).inner_margin(Margin { left: 20, right: 20, top: 8, bottom: 0 }))
            .show(ui, |ui| {
            Panel::bottom("rail-pad").exact_size(ME_SPACE).frame(Frame::NONE).show(ui, |_| {});
            ScrollArea::vertical().scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 10.0;
                for (i, g) in self.guilds.iter().enumerate() {
                    let unread = i > 0 && g.channels.iter().any(|c| self.unread.contains(&c.id)); // DMs show badges only, like Discord
                    let pings: u32 = g.channels.iter().filter_map(|c| self.mentions.get(&c.id)).sum();
                    let r = guild_icon(ui, g, self.guild == i, unread, pings);
                    if r.clicked() { switch = Some(i); }
                    if r.secondary_clicked() {
                        if self.settings.view_icons && !g.icon.is_empty() { self.viewer = Some((big(&g.icon), big(&g.icon))); } // ViewIcons: right-click shows it big
                        else if i > 0 { self.ctx_menu = Some(CtxMenu { target: Target::Guild(i), pos: r.interact_pointer_pos().unwrap_or(r.rect.right_top()), confirm: None }); }
                    }
                    if i == 0 { // a short line under the DM button, like Discord's
                        let (r, _) = ui.allocate_exact_size(vec2(40.0, 2.0), Sense::hover());
                        ui.painter().hline(r.x_range().shrink(4.0), r.center().y, Stroke::new(2.0, BORDER));
                    }
                }
                if add_server_button(ui).clicked() { self.join_box = Some(String::new()); } // Discord's "+": join by an invite
            });
        }).response.rect };
        if list { ui.painter().vline(rail.right() - 0.5, rail.y_range(), Stroke::new(1.0, BORDER)); }
        if let Some(i) = switch { self.switch_guild(i); }
        let current = self.guilds.get(self.guild).and_then(|g| g.channels.iter().find(|c| Some(&c.id) == self.channel.as_ref()));
        let channel_name = current.map(|c| c.name.clone());
        let group = current.filter(|c| self.guild == 0 && !c.members.is_empty()).map(|c| (c.members.clone(), c.owner.clone())); // group DM: who's in it, and whose it is
        let header_icon = current.filter(|_| self.guild == 0).map(|c| (c.icon.clone(), c.user_id.clone())); // DMs sit in slot 0
        let speaking = self.call.as_ref().map(|c| c.speaking.lock().unwrap().clone()).unwrap_or_default(); // for the green rings
        let presence = &self.presence;
        let status_of = |user_id: &str| presence.get(user_id).map(|p| p.status.as_str());
        let (mut settings_click, mut call_clicks, mut join) = (false, CallClicks::default(), None::<(Option<String>, String)>);
        let mut profile_click: Option<String> = None;
        let mut watch: Option<(Option<String>, String, String)> = None; // (guild, channel, streamer) clicked in the channel list
        let mut filter = self.dm_filter.clone();
        let mut menu_open = None; // a channel or DM right-clicked in the list
        let mut friends_click = false;
        let mut fold: Option<String> = None; // a category header clicked: fold it shut or open
        let mut dismiss_reconnect = false;
        // the phone layout's list screen: the channel list takes the rest of the width
        let side_panel = if mobile { Panel::left("channels").resizable(false).exact_size(ui.available_width()) } else { Panel::left("channels").resizable(true).default_size(294.0) };
        let side = if !list { Rect::NOTHING } else { side_panel.frame(Frame::new().fill(SIDEBAR)).show(ui, |ui| {
            Panel::bottom("me-pad").exact_size(ME_SPACE).frame(Frame::NONE).show(ui, |_| {});
            slide_panel(ui, Panel::bottom("call").frame(Frame::NONE), self.joining.is_some(), |ui| call_clicks = self.call_panel(ui));
            let again = self.reconnect_target().filter(|_| self.joining.is_none());
            slide_panel(ui, Panel::bottom("reconnect").frame(Frame::NONE), again.is_some(), |ui| {
                    let Some((guild, ch)) = again else { return };
                    Frame::new().fill(PANEL).corner_radius(8).stroke(Stroke::new(1.0, CARD_EDGE)).outer_margin(Margin { left: 8, right: 8, top: 0, bottom: 0 }).inner_margin(10).show(ui, |ui| {
                        ui.label(RichText::new("Call ongoing").strong().color(ONLINE));
                        rich_text(ui, &self.channel_name(&ch), 13.0, false, |t| RichText::new(t).small().color(MUTED));
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                            for id in self.in_voice.get(&ch).cloned().unwrap_or_default() {
                                if id == self.me_id { continue; }
                                let (name, pic) = self.person(&id);
                                avatar(ui, &name, &pic, 24.0, None, SIDEBAR).on_hover_text(name);
                            }
                        });
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui.add(egui::Button::new(RichText::new("Reconnect").strong().color(Color32::WHITE)).fill(ONLINE)).clicked() {
                                join = Some((guild.clone(), ch.clone()));
                            }
                            if ui.add(egui::Button::new(RichText::new("Dismiss").color(MUTED)).fill(INPUT)).clicked() {
                                dismiss_reconnect = true;
                            }
                        });
                    });
            });
            let Some(g) = self.guilds.get(self.guild) else { return };
            let dm = g.id == "@me";
            let head_area = Rect::from_min_size(ui.max_rect().min, vec2(ui.max_rect().width(), HEAD));
            if !dm && ui.rect_contains_pointer(head_area) { ui.painter().rect_filled(head_area.shrink2(vec2(4.0, 6.0)), 4.0, HOVER); } // under the name
            let head = Panel::top("side-head").exact_size(HEAD).frame(Frame::new().inner_margin(Margin::symmetric(10, 0))).show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    if dm { // Discord's "Find or start a conversation", as a filter
                        ui.add(TextEdit::singleline(&mut filter).hint_text(RichText::new("Find or start a conversation").size(14.0).color(TEXT))
                            .font(FontId::proportional(14.0)).align(egui::Align2::CENTER_CENTER).background_color(BORDER)
                            .desired_width(f32::INFINITY).margin(vec2(8.0, 6.0)));
                    } else {
                        ui.add_space(6.0);
                        rich_text(ui, &g.name, 16.0, false, |t| RichText::new(t).strong().size(16.0).color(TEXT));
                        let (r, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover()); // the ⌄ isn't in our fonts: drawn
                        let c = r.center();
                        ui.painter().line(vec![c + vec2(-4.0, -2.0), c + vec2(0.0, 2.0), c + vec2(4.0, -2.0)], Stroke::new(1.8, TEXT));
                    }
                });
            }).response.rect;
            ui.painter().hline(head.x_range(), head.bottom() - 0.5, Stroke::new(1.0, LINE));
            if !dm { // the server's name: a click (either button) opens its menu, as in Discord
                let r = ui.interact(head, egui::Id::unique("side-head-menu"), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
                if r.clicked() || r.secondary_clicked() {
                    menu_open = Some(CtxMenu { target: Target::Guild(self.guild), pos: egui::pos2(head.left() + 8.0, head.bottom() + 4.0), confirm: None });
                }
            }
            ui.multiply_opacity(appear(ui, "channels", &g.id));
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                Frame::new().inner_margin(Margin { left: 8, right: 8, top: 8, bottom: 8 }).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    if dm {
                        let pending = self.relationships.values().filter(|&&t| t == discord::INCOMING).count();
                        friends_click = friends_row(ui, self.channel.is_none(), pending);
                    }
                    let title = |ui: &mut egui::Ui, text: &str| {
                        ui.add_space(8.0);
                        ui.horizontal(|ui| { ui.add_space(10.0); ui.label(RichText::new(text).size(14.0).color(MUTED)); });
                        ui.add_space(4.0);
                    };
                    let (top, rest): (Vec<&discord::Channel>, Vec<_>) = g.channels.iter().partition(|c| dm && self.settings.pin_dms && self.settings.pinned_dms.contains(&c.id));
                    let pinned = top.len();
                    if dm { title(ui, if pinned > 0 { "Pinned" } else { "Direct Messages" }); }
                    let mut heading: Option<&str> = None; // the category whose header is drawn last
                    let opacity = ui.opacity();
                    for (n, c) in top.into_iter().chain(rest).enumerate() {
                        ui.set_opacity(opacity);
                        if n == pinned && n > 0 { title(ui, "Direct Messages"); }
                        if !c.category.is_empty() {
                            let key = format!("{}/{}", g.id, c.category);
                            let shut = self.collapsed.contains(&key);
                            if heading != Some(c.category.as_str()) {
                                heading = Some(&c.category);
                                if category_row(ui, &key, &c.category, shut).clicked() { fold = Some(key.clone()); }
                            }
                            // folded: only the open channel (and a voice channel we're in) stays, as in Discord
                            let ours = self.in_voice.get(&c.id).is_some_and(|p| p.contains(&self.me_id));
                            let stays = self.channel.as_ref() == Some(&c.id) || ours;
                            let t = spring(ui.ctx(), egui::Id::unique(("category", &key, "rows")), f32::from(!shut), SMOOTH); // unfolded, the others fade in
                            if shut && !stays { continue; }
                            if !stays { ui.multiply_opacity(t); }
                        }
                        let st = if c.user_id.is_empty() { None } else { status_of(&c.user_id) };
                        let people = self.in_voice.get(&c.id).filter(|p| !p.is_empty());
                        let live = |id: &String| self.voice_flags.get(id).is_some_and(|f| f.streaming);
                        let call = people.map(|p| (p.len(), p.iter().any(live)));
                        if dm && !filter.is_empty() && !c.name.to_lowercase().contains(&filter.to_lowercase()) { continue; }
                        if !(c.voice && people.is_some()) && skip_row(ui, channel_row_height(dm)) { continue; }
                        // like Discord: "In a call" beats member counts and activities
                        let busy = !c.user_id.is_empty() && self.in_voice.values().any(|p| p.contains(&c.user_id));
                        let sub = if !dm { None }
                            else if people.is_some() || busy { Some(("📞 In a call".to_owned(), ONLINE)) }
                            else if !c.members.is_empty() { Some((format!("{} Members", c.members.len() + 1), MUTED)) }
                            else { self.presence.get(&c.user_id).filter(|p| !p.activity.is_empty()).map(|p| (p.activity.clone(), MUTED)) };
                        let r = channel_row(ui, c, dm, st, self.channel.as_ref() == Some(&c.id), call, sub, self.unread.contains(&c.id), self.mentions.get(&c.id).copied().unwrap_or(0));
                        if self.settings.typing_indicator && self.is_typing_in(&c.id) {
                            let at = if dm { r.rect.right_bottom() + vec2(-26.0, -10.0) } else { r.rect.right_center() - vec2(26.0, 0.0) };
                            typing_dots(ui, at, TEXT);
                        }
                        if r.secondary_clicked() {
                            let target = if dm { Target::Dm { id: c.id.clone(), user: c.user_id.clone(), group: c.user_id.is_empty() } }
                                else { Target::Channel { id: c.id.clone(), guild: g.id.clone(), voice: c.voice } };
                            menu_open = Some(CtxMenu { target, pos: r.interact_pointer_pos().unwrap_or(r.rect.center()), confirm: None });
                        }
                        if r.clicked() {
                            if c.voice { join = Some((Some(g.id.clone()), c.id.clone())); } else { open = Some(c.id.clone()); }
                        }
                        // server voice channels list who's inside, like Discord
                        if let (true, Some(people)) = (c.voice, people) {
                            for id in people {
                                let (name, pic) = self.person(id);
                                let flags = self.voice_flags.get(id).copied().unwrap_or_default();
                                let r = ui.horizontal(|ui| {
                                    ui.set_min_height(32.0); // room for the green ring (29 px) without touching the next row
                                    ui.add_space(32.0);
                                    let a = avatar(ui, &name, &pic, 24.0, None, SIDEBAR);
                                    talk_ring(ui, id, a.rect.center(), 13.5, speaking.get(id));
                                    rich_text(ui, &name, 14.0, false, |t| RichText::new(t).size(14.0).color(CHANNEL));
                                    voice_icons(ui, flags);
                                    if flags.video { ui.label(RichText::new("🎥").small().color(MUTED)).on_hover_text("Camera on"); }
                                    if flags.streaming {
                                        let (b, _) = ui.allocate_exact_size(vec2(32.0, 14.0), Sense::hover());
                                        live_badge(ui, b.center());
                                    }
                                }).response;
                                let r = ui.interact(r.rect, ui.scope_id().with(("vc", id)), Sense::click());
                                if r.secondary_clicked() {
                                    menu_open = Some(CtxMenu { target: Target::User { id: id.clone() }, pos: r.interact_pointer_pos().unwrap_or(r.rect.center()), confirm: None });
                                }
                                if r.clicked() && !flags.streaming { profile_click = Some(id.clone()); }
                                if flags.streaming && *id != self.me_id && r.on_hover_text("Watch stream").clicked() {
                                    watch = Some((Some(g.id.clone()), c.id.clone(), id.clone()));
                                }
                            }
                        }
                    }
                });
            });
        }).response.rect };

        // the user panel floats over the bottom of the rail and the channel list, as in Discord
        let me_rect = Rect::from_min_max(egui::pos2(rail.left() + 8.0, side.bottom() - ME_SPACE + 8.0), egui::pos2(side.right() - 8.0, side.bottom() - 8.0));
        if list { egui::Area::new(egui::Id::unique("me-panel")).fade_in(false).fixed_pos(me_rect.min).order(egui::Order::Middle).show(ui.ctx(), |ui| {
            Frame::new().fill(PANEL).corner_radius(8).stroke(Stroke::new(1.0, Color32::from_rgb(0x3a, 0x3b, 0x42))).inner_margin(Margin::symmetric(8, 0)).show(ui, |ui| {
                ui.set_width(me_rect.width() - 18.0);
                ui.set_height(me_rect.height() - 2.0);
                ui.horizontal_centered(|ui| {
                    let mine = status_of(&self.me_id).unwrap_or("online");
                    if avatar(ui, &self.me, &self.me_avatar, 32.0, Some(mine), PANEL).on_hover_text("Your profile").clicked() { profile_click = Some(self.me_id.clone()); }
                    let (muted, deaf) = (self.self_mute, self.self_deaf);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        settings_click = icon_button(ui, "⚙", false, "User Settings").clicked();
                        call_clicks.deaf |= icon_button(ui, "headset", deaf, if deaf { "Undeafen" } else { "Deafen" }).clicked();
                        call_clicks.mute |= icon_button(ui, "mic", muted, if muted { "Unmute" } else { "Mute" }).clicked();
                        ui.add_space(4.0);
                        let names = ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            ui.add_space(9.0);
                            rich_text(ui, &self.me, 14.0, false, |t| RichText::new(t).strong().size(14.0).color(TEXT));
                            // a connection problem beats the status line
                            let (color, text) = if !self.status.is_empty() { (WARN, self.status.as_str()) }
                                else if self.joining.is_some() { (ONLINE, "In a call") } else { (MUTED, status_label(mine)) };
                            ui.add(egui::Label::new(RichText::new(text).size(12.0).color(color)).truncate().selectable(false));
                        }).response;
                        let r = ui.interact(names.rect, ui.scope_id().with("my-status"), Sense::click()).on_hover_text("Set your status");
                        if r.clicked() || r.secondary_clicked() { menu_open = Some(CtxMenu { target: Target::Me, pos: me_rect.left_top() - vec2(0.0, 270.0), confirm: None }); }
                    });
                });
            });
        }); }

        let mut pins_click = false; // the 📌 button: open or close the pins popup
        let mut search_click = false; // the 🔍 button: open or close the search popup
        let mut members_click = false; // the 👥 button: the member list, beside the chat or (phone) instead of it
        let mut invite_click = false; // a group DM's ➕ button: Invite to Group
        let head = if mobile && self.pane == Pane::List { Rect::NOTHING } else { Panel::top("header").exact_size(HEAD).frame(Frame::new().fill(MAIN).inner_margin(Margin::symmetric(if mobile { 6 } else { 16 }, 0))).show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                if mobile && back_button(ui).clicked() { back_click = true; }
                let name = if mobile && self.pane == Pane::Members { "Members" } else { channel_name.as_deref().unwrap_or(if self.guild == 0 { "Friends" } else { "Dancord" }) };
                if let Some((icon, user_id)) = &header_icon {
                    let st = if user_id.is_empty() { None } else { status_of(user_id) };
                    if avatar(ui, name, icon, 24.0, st, MAIN).clicked() && !user_id.is_empty() { profile_click = Some(user_id.clone()); }
                    ui.add_space(2.0);
                }
                match name.strip_prefix("# ") { // server channels: a muted "#" like Discord's icon
                    Some(rest) => {
                        ui.label(RichText::new("#").size(22.0).color(MUTED));
                        rich_text(ui, rest, 16.0, false, |t| RichText::new(t).strong().size(16.0).color(TEXT));
                    }
                    None => rich_text(ui, name, 16.0, false, |t| RichText::new(t).strong().size(16.0).color(TEXT)),
                }
                let actions = !(mobile && self.pane == Pane::Members); // the member screen's header is just its title
                if actions && self.channel.is_some() && self.guild != 0 { // servers: the member list, on and off
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icon_button(ui, "👥", false, if self.show_members { "Hide Member List" } else { "Show Member List" }).clicked() {
                            members_click = true;
                        }
                        if icon_button(ui, "📌", false, "Pinned Messages").clicked() { pins_click = true; }
                        if icon_button(ui, "🔍", false, "Search").clicked() { search_click = true; }
                    });
                }
                // DMs: start (or join) a call
                if let (Some(ch), true, true) = (&self.channel, self.guild == 0, actions) {
                    let here = self.joining.as_ref().is_some_and(|(_, c)| c == ch);
                    let others = self.in_voice.get(ch).is_some_and(|p| !p.is_empty());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some((_, owner)) = &group {
                            if icon_button(ui, "➕", false, "Invite to Group").clicked() { invite_click = true; }
                            if !owner.is_empty() { // the group's leader, by name
                                rich_text(ui, &self.person(owner).0, 13.0, false, |t| RichText::new(t).size(13.0).color(MUTED));
                                crown(ui, "Group Owner");
                            }
                        }
                        if group.is_some() && icon_button(ui, "👥", false, if self.show_members { "Hide Member List" } else { "Show Member List" }).clicked() {
                            members_click = true;
                        }
                        if icon_button(ui, "📌", false, "Pinned Messages").clicked() { pins_click = true; }
                        if icon_button(ui, "🔍", false, "Search").clicked() { search_click = true; }
                        if !here && icon_button(ui, "📞", false, if others { "Join Voice Call" } else { "Start Voice Call" }).clicked() {
                            join = Some((None, ch.clone()));
                        }
                        if others { ui.label(RichText::new(format!("{} in call", self.in_voice[ch].len())).small().color(ONLINE)); }
                    });
                }
            });
        }).response.rect };
        if head.is_positive() { ui.painter().hline(head.x_range(), head.bottom() - 0.5, Stroke::new(1.0, LINE)); }
        if let (true, Some(ch)) = (invite_click, self.channel.clone()) { // group invites are keyed by the group's own id
            self.invite_box = Some((ch.clone(), None));
            discord::create_invite(self.token.clone().unwrap_or_default(), ch.clone(), ch, self.tx.clone(), self.ctx.clone());
        }
        if members_click { if mobile { self.pane = Pane::Members } else { self.show_members = !self.show_members } }
        if back_click { self.pane = if self.pane == Pane::Members { Pane::Chat } else { Pane::List }; }
        let mut answer = None;
        let ringing = Panel::top("ringing").frame(Frame::new().fill(ONLINE.linear_multiply(0.25)).inner_margin(Margin::symmetric(16, 8)));
        slide_panel(ui, ringing, self.incoming.is_some(), |ui| {
            let Some(ch) = &self.incoming else { return };
            ui.horizontal(|ui| {
                rich_text(ui, &format!("📞 Incoming call: {}", self.channel_name(ch)), 15.0, false, |t| RichText::new(t).strong().color(TEXT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Ignore").clicked() { answer = Some(false); }
                    if ui.add(egui::Button::new(RichText::new("Join").strong().color(Color32::WHITE)).fill(ONLINE)).clicked() { answer = Some(true); }
                });
            });
        });
        match answer {
            Some(true) => join = self.incoming.clone().map(|ch| (None, ch)),
            Some(false) => self.incoming = None,
            None => {}
        }
        // a server's member list, as Discord lays it out: role groups shown apart, then Online, then Offline
        let members_shown = if mobile { pane == Pane::Members } else { self.show_members };
        let server = self.guilds.get(self.guild).filter(|_| self.guild != 0 && self.channel.is_some());
        if let Some(g) = server {
            let list = self.member_lists.get(&g.id).map_or(&[][..], |l| l.as_slice());
            member_panel(ui, "server-members", mobile, members_shown, |ui| {
                if let Some((online, all)) = self.more.member_counts.get(&g.id).filter(|_| self.settings.member_count) {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("{} online", fmt_count(*online))).size(13.0).color(ONLINE));
                        ui.label(RichText::new(format!("{} members", fmt_count(*all))).size(13.0).color(MUTED));
                    });
                }
                if list.is_empty() { ui.label(RichText::new("Loading members…").size(13.0).color(MUTED)); return; }
                ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    let mut color = None; // the group's role colour, for its members' names
                    for item in list {
                        match item {
                            discord::ListItem::Group { id, count } if !id.is_empty() => {
                                let (name, c) = match id.as_str() {
                                    "online" => ("Online".to_owned(), None),
                                    "offline" => ("Offline".to_owned(), None),
                                    _ => g.roles.get(id).cloned().unwrap_or_else(|| ("Members".into(), None)),
                                };
                                color = c.map(|c| Color32::from_rgb((c >> 16) as u8, (c >> 8) as u8, c as u8));
                                ui.add_space(10.0);
                                ui.label(RichText::new(format!("{} — {count}", name.to_uppercase())).size(12.0).strong().color(MUTED));
                                ui.add_space(2.0);
                            }
                            discord::ListItem::Group { .. } => {} // a row not sent yet
                            discord::ListItem::Member { id, name, avatar: pic, status, .. } => {
                                const ROW: f32 = 42.0;
                                if skip_row(ui, ROW) { continue; }
                                let r = ui.horizontal(|ui| {
                                    ui.set_min_height(ROW);
                                    avatar(ui, name, pic, 32.0, Some(status), SIDEBAR);
                                    let c = if status == "offline" { MUTED } else { color.unwrap_or(CHANNEL) };
                                    rich_text(ui, name, 15.0, false, |t| RichText::new(t).size(15.0).color(c));
                                    if *id == g.owner { crown(ui, "Server Owner"); }
                                    if let Some(f) = self.call_flags(id) { voice_icons(ui, f); }
                                }).response;
                                let r = ui.interact(r.rect, ui.scope_id().with(("server-member", id)), Sense::click());
                                if r.clicked() { profile_click = Some(id.clone()); }
                                if r.secondary_clicked() {
                                    menu_open = Some(CtxMenu { target: Target::User { id: id.clone() }, pos: r.interact_pointer_pos().unwrap_or(r.rect.center()), confirm: None });
                                }
                            }
                        }
                    }
                });
            });
        }
        if let Some((others, owner)) = &group {
            member_panel(ui, "members", mobile, members_shown, |ui| {
                ui.label(RichText::new(format!("Members — {}", others.len() + 1)).size(12.0).strong().color(MUTED));
                ui.add_space(4.0);
                ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    for id in std::iter::once(&self.me_id).chain(others) {
                        let (name, pic) = self.person(id);
                        let r = ui.horizontal(|ui| {
                            avatar(ui, &name, &pic, 32.0, Some(status_of(id).unwrap_or("offline")), SIDEBAR);
                            rich_text(ui, &name, 15.0, false, |t| RichText::new(t).size(15.0).color(CHANNEL));
                            if id == owner { crown(ui, "Group Owner"); }
                            if let Some(f) = self.call_flags(id) { voice_icons(ui, f); }
                        }).response;
                        let r = ui.interact(r.rect, ui.scope_id().with(("member", id)), Sense::click());
                        if r.clicked() { profile_click = Some(id.clone()); }
                        if r.secondary_clicked() {
                            menu_open = Some(CtxMenu { target: Target::User { id: id.clone() }, pos: r.interact_pointer_pos().unwrap_or(r.rect.center()), confirm: None });
                        }
                    }
                });
            });
        }
        if settings_click { self.show_settings = !self.show_settings; }
        self.dm_filter = filter;
        if friends_click { self.channel = None; self.pane = Pane::Chat; }
        if let Some(k) = fold { if !self.collapsed.remove(&k) { self.collapsed.insert(k); } }
        if menu_open.is_some() { self.ctx_menu = menu_open; }
        if let Some(id) = profile_click { self.open_profile(id); }
        self.apply_call_clicks(call_clicks);
        if let Some((g, c, user)) = watch { self.watch(g, c, &user); }
        if dismiss_reconnect { self.reconnect = None; }
        if let Some((g, c)) = join { self.join_call(g, c); }
        if let Some(id) = open { self.open_channel(id); self.pane = Pane::Chat; }
        let overlay_open = self.overlay_open(); // before any of them sees this frame's Escape and closes
        if let (Some(ch), Some(name), true) = (self.channel.clone(), &channel_name, chat) {
            // files dropped onto the window wait above the message box of the open channel
            let mut files: Vec<PathBuf> = ui.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).filter(|p| p.is_file()).collect());
            // and pasted ones (Ctrl+V): files copied in Explorer, or a copied picture
            if ui.memory(|m| m.has_focus(composer_id())) {
                files.extend(self.pasted_files());
                if files.is_empty() { files.extend(ui.input(|i| i.events.iter().find_map(|e| match e { egui::Event::PasteImage(img) => pasted_png(img), _ => None }))); }
            }
            let id = composer_id();
            let mut text = std::mem::take(&mut self.input);
            let suggest = self.suggest_keys(ui, &ch, id, &mut text);
            self.input = text;
            // Up in an empty box edits our last message, as in Discord
            if self.input.is_empty() && ui.memory(|m| m.has_focus(id)) && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp))
                && let Some(last) = self.msgs.get(&ch).and_then(|l| l.iter().rfind(|m| m.author_id == self.me_id && !m.deleted && !m.forwarded && system_line(m).is_none())).map(|m| m.id.clone()) {
                self.start_edit(&ch, &last);
            }
            let mut present = false; // Jump To Present was clicked, or we sent something from further back
            Panel::bottom("input").frame(Frame::new().fill(MAIN).inner_margin(Margin { left: 8, right: 8, top: 8, bottom: 2 })).show(ui, |ui| {
                reveal(ui, ("older", &ch), self.more.old_view.contains(&ch), |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("You're viewing older messages").size(13.0).color(MUTED));
                        present = ui.link(RichText::new("Jump To Present").size(13.0).strong()).clicked();
                    });
                });
                reveal(ui, ("reply", &ch), self.reply_to.is_some(), |ui| {
                    let Some((_, who, ping)) = &self.reply_to else { return };
                    let (text, ping) = (format!("Replying to {who}"), *ping);
                    ui.horizontal(|ui| {
                        rich_text(ui, &text, 13.0, false, |t| RichText::new(t).small().color(MUTED));
                        if ui.add(egui::Button::new(RichText::new(if ping { "@ ON" } else { "@ OFF" }).small().strong().color(if ping { LINK } else { MUTED })).frame(false).small())
                            .on_hover_text("Whether they're pinged by your reply").clicked() && let Some(r) = &mut self.reply_to { r.2 = !ping; }
                        // Escape closes an open edit first
                        if ui.small_button("✕").clicked() || (!overlay_open && !self.editing.contains_key(&ch) && ui.input(|i| i.key_pressed(Key::Escape))) {
                            self.reply_to = None;
                        }
                    });
                });
                let mut unstage = None;
                reveal(ui, ("uploads", &ch), self.uploads.iter().any(|u| u.channel == ch), |ui| for u in self.uploads.iter().filter(|u| u.channel == ch) { upload_bar(ui, u); });
                let composer = Frame::new().fill(INPUT).stroke(Stroke::new(1.0, CARD_EDGE)).corner_radius(8).inner_margin(Margin::symmetric(14, 15)).show(ui, |ui| ui.vertical(|ui| {
                    // files waiting to go with the next message, as Discord shows them: a card each, ✕ to take one off
                    reveal(ui, ("staged", &ch), self.staged.get(&ch).is_some_and(|l| !l.is_empty()), |ui| {
                        let Some(list) = self.staged.get(&ch) else { return };
                        ScrollArea::horizontal().id_salt("staged").show(ui, |ui| ui.horizontal(|ui| for (i, p) in list.iter().enumerate() {
                            let (card, _) = ui.allocate_exact_size(vec2(176.0, 196.0), Sense::hover());
                            ui.painter().rect_filled(card, 6.0, MAIN);
                            let pic = Rect::from_min_size(card.min + vec2(8.0, 8.0), vec2(160.0, 150.0));
                            if previewable(p) { ui.put(pic, egui::Image::new(staged_uri(p)).max_size(pic.size()).maintain_aspect_ratio(true).corner_radius(4)); }
                            else { ui.painter().text(pic.center(), Align2::CENTER_CENTER, "📄", FontId::proportional(56.0), CHANNEL); }
                            let file = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                            ui.put(Rect::from_min_size(egui::pos2(pic.left(), pic.bottom() + 6.0), vec2(pic.width(), 24.0)),
                                egui::Label::new(RichText::new(file).size(13.0).color(TEXT)).truncate());
                            let x = Rect::from_min_size(egui::pos2(card.right() - 30.0, card.top() + 4.0), Vec2::splat(26.0));
                            if ui.put(x, egui::Button::new(RichText::new("✕").color(DELETED)).fill(INPUT).corner_radius(6)).on_hover_text("Remove Attachment").clicked() { unstage = Some(i); }
                        }));
                        ui.add_space(6.0);
                        ui.separator();
                    });
                    ui.horizontal(|ui| {
                    #[cfg(not(target_os = "android"))] // shortcut: Android's file picker (an Intent) comes with the Java glue
                    if ui.add(egui::Button::new(RichText::new("+").size(24.0).color(CHANNEL)).frame(false)).on_hover_text("Upload a File").clicked() {
                        if let Some(picked) = rfd::FileDialog::new().pick_files() { files.extend(picked); }
                    }
                    let send = !self.too_big && ui.memory(|m| m.has_focus(id)) && ui.input(|i| i.key_pressed(Key::Enter) && !i.modifiers.shift);
                    if send { ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)); } // Shift+Enter still makes a new line
                    let text_w = ui.available_width() - 90.0;
                    ScrollArea::vertical().max_height(180.0).min_scrolled_height(0.0).max_width(text_w).show(ui, |ui| {
                        let mut layouter = emoji_layouter;
                        let out = TextEdit::multiline(&mut self.input).id(id).frame(Frame::NONE).desired_rows(1).desired_width(text_w)
                            .hint_text(format!("Message {name}")).layouter(&mut layouter).show(ui);
                        paint_input_emoji(ui, &out.galley, out.galley_pos, &self.input);
                        // others see "… is typing"; Discord shows it ~10 s per ping
                        if out.response.changed() && !self.input.is_empty() && !self.settings.silent_typing && self.typing_sent.elapsed() > Duration::from_secs(8) {
                            self.typing_sent = std::time::Instant::now();
                            discord::typing(self.token.clone().unwrap(), ch.clone(), self.tx.clone(), self.ctx.clone());
                        }
                    });
                    for (tab, label) in [(Picker::Gif, "GIF"), (Picker::Emoji, "🙂")] {
                        let on = self.picker == Some(tab);
                        if ui.add(egui::Button::new(RichText::new(label).size(18.0).strong().color(if on { TEXT } else { CHANNEL })).frame(false)).clicked() {
                            self.picker = if on && !self.picker_edit { None } else { Some(tab) };
                            self.picker_edit = false;
                        }
                    }
                    if send {
                        let raw = std::mem::take(&mut self.input);
                        let text = self.outgoing(&ch, &plugins::text_command(raw.trim()));
                        let (token, tx, ctx) = (self.token.clone().unwrap(), self.tx.clone(), self.ctx.clone());
                        let staged = self.staged.remove(&ch).filter(|l| !l.is_empty());
                        let sends = staged.is_some() || !text.trim().is_empty();
                        present |= sends && self.more.old_view.contains(&ch);
                        let reply = if sends { self.take_reply() } else { None };
                        if let Some(staged) = staged {
                            for p in &staged { ui.ctx().forget_image(&staged_uri(p)); }
                            self.uploads.push(discord::upload(token, ch.clone(), text, staged, reply, self.settings.anonymise_files, tx, ctx));
                        } else if !text.trim().is_empty() {
                            discord::send_message(token, ch.clone(), text, reply, tx, ctx);
                        }
                    }
                    });
                })).response.rect;
                if let Some(i) = unstage && let Some(list) = self.staged.get_mut(&ch) { ui.ctx().forget_image(&staged_uri(&list.remove(i))); }
                let mut text = std::mem::take(&mut self.input);
                self.suggest_popup(ui, suggest, id, &mut text, composer);
                self.input = text;
                let typers = self.typers(&ch);
                ui.add_space(2.0);
                let line = ui.label(RichText::new(typers.trim_end_matches('…')).small().color(MUTED)).rect; // always takes a line, so the box doesn't jump
                if !typers.is_empty() { typing_dots(ui, line.right_center() + vec2(5.0, 1.0), MUTED); }
            });
            if present { self.open_channel(ch.clone()); }
            if !files.is_empty() {
                self.stage(&ch, files);
                ui.memory_mut(|m| m.request_focus(composer_id())); // straight on to typing the message that goes with it
            }
        }
        if pins_click { self.more.search = None; self.toggle_pins(); }
        if search_click && let Some(ch) = self.channel.clone() {
            self.pins = None;
            self.more.search = if self.more.search.is_some() { None } else {
                let guild = self.guilds.get(self.guild).filter(|_| self.guild != 0).map(|g| g.id.clone());
                Some(Search { guild, channel: ch, text: String::new(), asked: String::new(), loading: None, focused: false, found: None })
            };
        }
        self.pins_ui();
        self.search_ui();
        if chat { CentralPanel::default().frame(Frame::new().fill(MAIN)).show(ui, |ui| {
            let loaded = self.channel.as_ref().and_then(|c| self.msgs.get(c)).is_some_and(|l| !l.is_empty());
            ui.multiply_opacity(appear(ui, "chat", (self.guild, &self.channel, loaded)));
            if self.guild == 0 && self.channel.is_none() { self.friends_ui(ui); return; } // the DM home: Friends, as in Discord
            let channel = self.channel.clone().unwrap_or_default();
            let mut action = None;
            let mut edit = self.editing.remove(&channel); // back in its place below
            let (mut edit_rect, mut suggest) = (None, None);
            if let Some(e) = &mut edit {
                let id = edit_id(&e.msg);
                suggest = self.suggest_keys(ui, &channel, id, &mut e.text);
                if ui.memory(|m| m.has_focus(id)) && ui.input_mut(|i| !i.modifiers.shift && i.consume_key(Modifiers::NONE, Key::Enter)) { action = Some(Action::EditSave); }
                else if !overlay_open && ui.input(|i| i.key_pressed(Key::Escape)) { action = Some(Action::EditCancel); }
            }
            let Some(list) = self.channel.as_ref().and_then(|c| self.msgs.get(c)) else {
                ui.centered_and_justified(|ui| ui.label(RichText::new("Pick a channel to start chatting").size(16.0).color(MUTED)));
                return;
            };
            let playing = self.playing.as_ref().filter(|p| !p.done.load(Ordering::Relaxed));
            let video = self.video.as_ref().filter(|v| !v.done.load(Ordering::Relaxed));
            let mut vid_vol = (self.video_volume, self.video_prev_volume);
            let vid_drag = self.video_vol_drag;
            let mut vid_drag_now = false;
            let set = self.settings.clone();
            let mut need: Vec<String> = Vec::new(); // invites shown but not looked up yet
            let (mut jumped, mut hidden_jump) = (false, false); // the message we're jumping to was drawn; is hidden by NoBlockedMessages
            let mut heights = std::mem::take(&mut self.msg_heights);
            if heights.len() > 20_000 { heights.clear(); } // every message ever drawn: forget them now and then, they're re-measured
            // a message that just came: it fades in, and the list glides up to make room (opening a channel or loading older ones doesn't)
            let glide = egui::Id::unique(("glide", &channel));
            let there = drawn_before(ui.ctx(), glide);
            let before = self.more.end.take().filter(|(ch, last, _)| there && *ch == channel && list.last().is_some_and(|m| m.id != *last)
                && list.iter().rev().skip(1).take(5).any(|m| m.id == *last)).map(|(.., y)| y);
            if before.is_some() && let Some(m) = list.last() { self.more.fresh = Some((m.id.clone(), ui.input(|i| i.time))); }
            let by = spring(ui.ctx(), glide.with("by"), 0.0, SMOOTH);
            let scrolled = ScrollArea::vertical().stick_to_bottom(true).auto_shrink(false).show(ui, |ui| {
                let (from, clip) = (ui.painter().add(egui::Shape::Noop), ui.clip_rect());
                // gliding, what's just above the chat still shows: draw it too, unless a click could land there (it's the header's)
                let above = Rect::from_x_y_ranges(clip.x_range(), clip.top() - by.max(0.0)..=clip.top());
                if by > 0.0 && !ui.input(|i| i.pointer.latest_pos().map_or(i.has_touch_screen(), |p| above.contains(p))) { ui.set_clip_rect(clip.union(above)); }
                Frame::new().inner_margin(Margin { left: 16, right: 16, top: 4, bottom: 12 }).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    // messages well out of view take their last measured height without being laid out: long chats scroll smoothly
                    let (width, view) = (ui.available_width(), ui.clip_rect().expand(600.0));
                    if (list.len() >= 50 || self.more.old_view.contains(&channel) || self.scrolled_back.contains(&channel)) && !list.is_empty() && !self.history_done.contains(&channel) {
                        ui.vertical_centered(|ui| {
                            let loading = self.loading_older.as_ref() == Some(&channel);
                            if ui.add_enabled(!loading, egui::Button::new(if loading { "Loading…" } else { "Load older messages" })).clicked() {
                                action = Some(Action::Older(list[0].id.clone()));
                            }
                        });
                    }
                    let mut prev: Option<(&str, &str, i64)> = None; // (author_id, author, time) of the last normal message
                    let (mut day, mut day_secs) = (None, 0..0);
                    for m in list {
                        let jump = self.more.jump.as_ref().filter(|(id, _)| *id == m.id).map(|(_, since)| *since); // Some: the one to scroll to
                        if set.no_blocked && self.is_blocked(&m.author_id) { hidden_jump |= jump.is_some(); continue; }
                        if !day_secs.contains(&m.when) && let Some((d, secs)) = local_day(m.when) {
                            day_secs = secs;
                            if day != Some(d) { // a new day: Discord's centred date between two lines
                                if day.is_some() { date_divider(ui, d); }
                                (day, prev) = (Some(d), None);
                            }
                        }
                        if let Some(text) = system_line(m) { // "Varmite started a call." and friends
                            prev = None;
                            ui.add_space(8.0);
                            let bg = ui.painter().add(egui::Shape::Noop);
                            let row = ui.horizontal(|ui| {
                                ui.add_space(if set.compact { 0.0 } else { 12.0 });
                                let (icon, color) = if m.kind == 3 { ("📞", ONLINE) } else { ("➜", MUTED) };
                                ui.label(RichText::new(icon).color(color));
                                ui.add_space(if set.compact { 4.0 } else { 18.0 });
                                rich_text(ui, &text, 16.0, false, |t| RichText::new(t).size(16.0).color(MUTED));
                                ui.label(RichText::new(fmt_time(m.when, set.time_24h)).small().color(MUTED));
                            }).response;
                            if let Some(since) = jump { light_up(ui, bg, row.rect, since); jumped = true; }
                            continue;
                        }
                        // Discord groups an author's messages unless 7+ minutes pass or one is a reply
                        let first = !prev.is_some_and(|(id, a, t)| id == m.author_id && a == m.author && m.when - t < 7 * 60) || m.reply.is_some();
                        prev = Some((&m.author_id, &m.author, m.when));
                        let top = ui.cursor().top();
                        let editing = edit.as_ref().is_some_and(|e| e.msg == m.id); // always laid out: its box would lose the focus
                        if !editing && jump.is_none() && let Some(&(w, h)) = heights.get(&m.id) && w == width && (top > view.bottom() || top + h < view.top()) {
                            ui.add_space(h);
                            continue;
                        }
                        if first { ui.add_space(if set.compact { 6.0 } else { 14.0 }); }
                        let p = self.presence.get(&m.author_id);
                        let indent = if set.compact { 0.0 } else { 46.0 }; // compact mode has no avatar column
                        if let Some(r) = &m.reply {
                            let line = ui.horizontal(|ui| {
                                ui.add_space(indent);
                                rich_text(ui, &format!("↪ {}: {}", r.author, one_line(&r.text, set.time_24h)), 13.0, false, |t| RichText::new(t).small().color(MUTED));
                            }).response;
                            let line = ui.interact(line.rect, ui.scope_id().with(("reply", &m.id)), Sense::click());
                            if line.on_hover_text("Jump to this message").clicked() { action = Some(Action::Jump(r.id.clone())); }
                        }
                        let hover_bg = ui.painter().add(egui::Shape::Noop); // filled in below once the row's size is known
                        let seen = drawn_before(ui.ctx(), egui::Id::unique(("message", &m.id)));
                        let shown = self.more.fresh.as_ref().filter(|(id, _)| *id == m.id).map_or(1.0, |(_, since)| progress(ui.ctx(), *since));
                        let row = ui.horizontal_top(|ui| {
                            ui.multiply_opacity(shown);
                            if !set.compact {
                                if first {
                                    let r = avatar(ui, &m.author, &m.avatar, 40.0, p.map(|p| p.status.as_str()), MAIN);
                                    if r.secondary_clicked() { action = Some(Action::UserMenu(m.author_id.clone())); }
                                    else if r.on_hover_text("View profile").clicked() { action = Some(Action::Profile(m.author_id.clone())); }
                                } else { ui.allocate_exact_size(vec2(40.0, 0.0), Sense::hover()); } // same spacing as the avatar
                                ui.add_space(6.0);
                            }
                            ui.vertical(|ui| {
                                if first {
                                    ui.horizontal(|ui| {
                                        let name = ui.scope(|ui| rich_text(ui, &m.author, 16.0, false, |t| RichText::new(t).strong().size(16.0).variation(b"wght", 700.0).color(Color32::WHITE))).response; // real bold: Noto Sans is a variable font
                                        let nr = ui.interact(name.rect, ui.scope_id().with(("name", &m.id)), Sense::click());
                                        if nr.secondary_clicked() { action = Some(Action::UserMenu(m.author_id.clone())); }
                                        else if nr.on_hover_text("View profile").clicked() {
                                            action = Some(Action::Profile(m.author_id.clone()));
                                        }
                                        if set.show_me_your_name && !m.username.is_empty() && m.username != m.author {
                                            ui.label(RichText::new(format!("@{}", m.username)).color(MUTED));
                                        }
                                        if set.platform_indicators { if let Some(p) = p { platform_icons(ui, p); } }
                                        ui.label(RichText::new(fmt_time(m.when, set.time_24h)).small().color(MUTED));
                                    });
                                }
                                if m.forwarded { ui.label(RichText::new("↪ Forwarded").size(13.0).italics().color(MUTED)); }
                                for (n, old) in m.history.iter().enumerate() { // MessageLogger: earlier versions, oldest first
                                    message_text(ui, &format!("{}/{n}", m.id), old, 13.0, MUTED, set.time_24h, |ui| { ui.label(RichText::new("(edited)").small().color(MUTED)); });
                                }
                                if let Some(e) = edit.as_mut().filter(|_| editing) {
                                    let (rect, act) = edit_box(ui, e);
                                    edit_rect = Some(rect);
                                    if act.is_some() { action = act; }
                                } else if !m.content.is_empty() || m.edited.is_some() || m.deleted {
                                    let color = if m.deleted { DELETED } else { TEXT };
                                    message_text(ui, &m.id, &m.content, 16.0, color, set.time_24h, |ui| {
                                        if m.deleted { ui.label(RichText::new("(deleted)").small().color(DELETED)); }
                                        else if let Some(at) = m.edited { ui.label(RichText::new("(edited)").small().color(MUTED)).on_hover_text(fmt_full(at, set.time_24h)); }
                                    });
                                }
                                for code in discord::invite_codes(&m.content) { // invite links: a card each, as in Discord
                                    let state = self.invites.get(&code);
                                    if state.is_none() { need.push(code.clone()); }
                                    let inv = state.and_then(|s| s.as_ref());
                                    let joined = inv.and_then(|r| r.as_ref().ok()).is_some_and(|i| !i.guild_id.is_empty() && self.guilds.iter().any(|g| g.id == i.guild_id));
                                    ui.add_space(4.0);
                                    if let Some(a) = invite_card(ui, &code, inv, joined, self.joining_invites.contains(&code)) { action = Some(a); }
                                }
                                for (n, media) in m.media.iter().enumerate() {
                                    if let Media::Spoiler(inside) = media {
                                        let size = match &**inside { Media::Image { w, h, .. } | Media::Video { w, h, .. } => discord::fit(*w, *h).into(), _ => vec2(300.0, 56.0) };
                                        if covered(ui, egui::Id::unique("spoiler").with((&m.id, "media", n)), size) { continue; }
                                    }
                                    match media_ui(ui, media, playing, video, &mut vid_vol, vid_drag, &mut vid_drag_now) {
                                        Some(Action::VideoMenu(link)) => {
                                            let pos = ui.input(|i| i.pointer.interact_pos()).unwrap_or_default();
                                            action = Some(Action::Menu(MsgMenu { id: m.id.clone(), own: m.author_id == self.me_id && !m.deleted, content: m.content.clone(),
                                                author: m.author.clone(), pos, video_link: Some(link) }));
                                        }
                                        Some(a) => action = Some(a),
                                        None => {}
                                    }
                                }
                                if !m.reactions.is_empty() {
                                    ui.horizontal_wrapped(|ui| for r in &m.reactions {
                                        // Discord's chips: yours tinted blurple with an outline, others plain
                                        let id = egui::Id::unique(("reaction", &m.id, &r.key));
                                        let mine = glow(ui, id, r.me);
                                        let (fill, edge) = (INPUT.lerp_to_gamma(Color32::from_rgb(0x3b, 0x3f, 0x65), mine), CARD_EDGE.lerp_to_gamma(ACCENT, mine));
                                        let pic = match discord::twemoji(&r.emoji) {
                                            Some(png) => twemoji_image(&r.emoji, png),
                                            None => egui::Image::new(r.url.clone()),
                                        };
                                        let b = egui::Button::image_and_text(pic.fit_to_exact_size(Vec2::splat(16.0)), RichText::new(r.count.to_string()).size(14.0).strong().color(TEXT))
                                            .fill(fill).stroke(Stroke::new(1.0, edge)).corner_radius(8).min_size(vec2(0.0, 26.0));
                                        let from = ui.painter().add(egui::Shape::Noop);
                                        let chip = ui.add(b);
                                        shift(ui, from, scaled(chip.rect.center(), spring_from(ui.ctx(), id, f32::from(!seen), 1.0, BOUNCY).max(0.01))); // a new one pops up
                                        if chip.on_hover_text(&r.emoji).clicked() { action = Some(Action::React(m.id.clone(), r.key.clone(), !r.me)); }
                                    });
                                }
                            });
                        });
                        let mut rect = row.response.rect;
                        rect.max.x = rect.max.x.max(ui.clip_rect().right() - 16.0); // the whole line counts, out to the member list
                        // hovered: highlight + quick actions. The toolbar is its own layer above the message, so being on it
                        // counts too; otherwise reaching for it un-hovers the message and it flickers away under the mouse.
                        let tools = ui.scope_id().with(("tools", &m.id));
                        let row_rect = rect.expand2(vec2(0.0, ui.spacing().item_spacing.y / 2.0)).intersect(ui.clip_rect()); // no overlap with neighbours
                        let hovered = ui.ctx().pointer_hover_pos().is_some_and(|p| match ui.ctx().layer_id_at(p) {
                            Some(l) if l.id == tools => true,
                            Some(l) if l == ui.layer_id() => row_rect.contains(p),
                            _ => false,
                        });
                        let own = m.author_id == self.me_id && !m.deleted;
                        if hovered {
                            ui.painter().set(hover_bg, egui::Shape::rect_filled(rect.expand2(vec2(16.0, 2.0)), 0.0, MSG_HOVER));
                        }
                        if let Some(since) = jump { light_up(ui, hover_bg, rect, since); jumped = true; }
                        if hovered && !editing {
                            let at = egui::pos2(rect.right() - if own { 190.0 } else { 170.0 }, rect.top() - 14.0).max(ui.clip_rect().min);
                            egui::Area::new(tools).fixed_pos(at).order(egui::Order::Foreground).show(ui.ctx(), |ui| {
                                Frame::new().fill(INPUT).corner_radius(8).inner_margin(4).stroke(Stroke::new(1.0, CARD_EDGE)).show(ui, |ui| ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 2.0;
                                    for e in ["❤️", "👍", "🔥"] {
                                        let Some(png) = discord::twemoji(e) else { continue };
                                        let add = !m.reactions.iter().any(|r| r.key == e && r.me);
                                        if ui.add(egui::Button::image(twemoji_image(e, png).fit_to_exact_size(Vec2::splat(18.0))).frame(false)).on_hover_text("React").clicked() {
                                            action = Some(Action::React(m.id.clone(), e.to_owned(), add));
                                        }
                                    }
                                    if own && !m.forwarded && ui.add(egui::Button::new(RichText::new("✏").size(16.0)).frame(false)).on_hover_text("Edit").clicked() {
                                        action = Some(Action::EditStart(m.id.clone()));
                                    }
                                    if ui.add(egui::Button::new(RichText::new("↩").size(16.0)).frame(false)).on_hover_text("Reply").clicked() {
                                        action = Some(Action::Reply(m.id.clone(), m.author.clone()));
                                    }
                                    let more = ui.add(egui::Button::new(RichText::new("⋯").size(16.0)).frame(false)).on_hover_text("More");
                                    if more.clicked() {
                                        action = Some(Action::Menu(MsgMenu { id: m.id.clone(), own: m.author_id == self.me_id && !m.deleted, content: m.content.clone(),
                                            author: m.author.clone(), pos: more.rect.left_bottom(), video_link: None }));
                                    }
                                }));
                            });
                        }
                        // right-click a message for its menu
                        if action.is_none() && ui.input(|i| i.pointer.secondary_clicked()) && ui.rect_contains_pointer(rect) { // the author has their own menu
                            let pos = ui.input(|i| i.pointer.interact_pos()).unwrap_or_default();
                            action = Some(Action::Menu(MsgMenu { id: m.id.clone(), own: m.author_id == self.me_id && !m.deleted, content: m.content.clone(), author: m.author.clone(), pos, video_link: None }));
                        }
                        heights.insert(m.id.clone(), (width, ui.cursor().top() - top));
                    }
                });
                if by != 0.0 { // only the picture, and cut off where the chat ends as always
                    let to = ui.painter().add(egui::Shape::Noop);
                    ui.ctx().graphics_mut(|g| for i in from.0..to.0 {
                        g.entry(ui.layer_id()).mutate_shape(egui::layers::ShapeIdx(i), |s| {
                            s.clip_rect = s.clip_rect.translate(vec2(0.0, by)).intersect(clip);
                            s.transform_after_tessellation = egui::emath::TSTransform::from_translation(vec2(0.0, by)) * s.transform_after_tessellation;
                        });
                    });
                }
            });
            // sticking to the bottom, the list jumps up by the new message's height in the next pass: start from as much below
            if let Some(y) = before {
                let jump = (scrolled.state.unclamped_offset().y - y).clamp(0.0, scrolled.inner_rect.height());
                ui.data_mut(|d| if let Some(mut s) = d.get_temp::<Spring>(glide.with("by")) { s.x += jump; d.insert_temp(glide.with("by"), s); });
            }
            self.more.end = list.last().map(|m| (channel.clone(), m.id.clone(), scrolled.state.unclamped_offset().y));
            self.msg_heights = heights;
            if hidden_jump {
                self.more.jump = None;
                self.handle(Ev::Status("That message is from someone you blocked.".into()));
            }
            if jumped && let Some((_, since)) = &mut self.more.jump {
                if since.get_or_insert_with(std::time::Instant::now).elapsed() > Duration::from_secs(2) { self.more.jump = None; }
                self.ctx.request_repaint_after(Duration::from_millis(100));
            }
            if let Some(mut e) = edit {
                if let Some(rect) = edit_rect { self.suggest_popup(ui, suggest, edit_id(&e.msg), &mut e.text, rect); }
                self.editing.insert(channel.clone(), e);
            }
            for code in need { // each looked up once; its card shows "Loading" meanwhile
                self.invites.insert(code.clone(), None);
                discord::fetch_invite(self.token.clone().unwrap_or_default(), code, self.tx.clone(), self.ctx.clone());
            }
            (self.video_volume, self.video_prev_volume, self.video_vol_drag) = (vid_vol.0, vid_vol.1, vid_drag_now);
            let token = self.token.clone().unwrap();
            match action {
                Some(Action::Voice(url)) => self.toggle_voice(url),
                Some(Action::Seek(url, frac)) => {
                    if !self.playing.as_ref().is_some_and(|p| p.url == url && !p.done.load(Ordering::Relaxed)) { self.toggle_voice(url); }
                    if let Some(p) = &self.playing { p.seek(frac); }
                }
                Some(Action::Video(src)) => self.toggle_video(src),
                Some(Action::VideoFullscreen(src)) => {
                    if !self.video.as_ref().is_some_and(|v| v.url == src && !v.done.load(Ordering::Relaxed)) {
                        self.toggle_video(src);
                    }
                    self.set_video_fullscreen(true);
                }
                Some(Action::VideoMenu(_)) => {}
                Some(Action::View(full, link)) => self.viewer = Some((full, link)),
                Some(Action::Join(code)) => self.join(code),
                Some(Action::GoTo(id)) => { self.open_guild(&id); }
                Some(Action::React(id, key, add)) => discord::react(token, channel, id, &key, add, self.tx.clone(), self.ctx.clone()),
                Some(Action::Jump(id)) => self.jump_to(&channel, &id),
                Some(Action::Older(before)) => {
                    self.loading_older = Some(channel.clone());
                    self.scrolled_back.insert(channel.clone()); // a new message mustn't push out the first one meanwhile: the answer goes before it
                    discord::fetch_older(token, channel, before, self.tx.clone(), self.ctx.clone());
                }
                Some(Action::Menu(menu)) => self.menu = Some(menu),
                Some(Action::Profile(id)) => self.open_profile(id),
                Some(Action::UserMenu(id)) => {
                    let pos = ui.input(|i| i.pointer.interact_pos()).unwrap_or_default();
                    self.ctx_menu = Some(CtxMenu { target: Target::User { id }, pos, confirm: None });
                }
                Some(Action::Reply(id, author)) => { self.reply_to = Some((id, author, true)); self.ctx.memory_mut(|m| m.request_focus(composer_id())); }
                Some(Action::EditStart(id)) => self.start_edit(&channel, &id),
                Some(Action::EditSave) => self.save_edit(&channel),
                Some(Action::EditCancel) => self.end_edit(&channel),
                Some(Action::EditEmoji) => {
                    self.picker = if self.picker.is_some() && self.picker_edit { None } else { Some(Picker::Emoji) };
                    self.picker_edit = true;
                }
                None => {}
            }
        }); }
        // after the messages: the click that picks an emoji takes the focus off the edit box, and this gives it back
        if let Some(ch) = self.channel.clone().filter(|_| chat) { self.picker_ui(&ch); }
        self.message_menu();
        self.ctx_menu_ui();
        self.profile_ui();
        self.viewer_ui(); // after the profile, so a picture opened from it sits on top
        self.video_fullscreen_ui();
        self.settings_ui();
        self.join_box_ui();
        self.too_big_ui();
        self.delete_box_ui();
        self.invite_box_ui();
        self.server_settings_ui();
        self.stream_ui();
        self.video_ui();
        self.go_live_ui();
        self.switcher_ui();
        press_motion(ui.ctx(), &mut self.more.pressed);
        if mobile { screen_motion(ui, pane, pane_from, pane_area, &mut self.more.shown, &mut self.more.left); } else { (self.more.shown, self.more.left) = (None, None); }
        overlay_motion(ui.ctx(), &mut self.more.ghosts);
        self.open_links_here();
    }

    /// "Alice is typing…" for the channel, or "" (typing pings last ~10 s).
    fn typers(&self, channel: &str) -> String {
        let names: Vec<String> = self.typing.get(channel).into_iter().flatten()
            .filter(|(id, t)| **id != self.me_id && t.elapsed() < Duration::from_secs(10))
            .map(|(id, _)| self.users.get(id).map_or("Someone".into(), |u| u.0.clone())).collect();
        if !names.is_empty() { self.ctx.request_repaint_after(Duration::from_secs(1)); } // so the line clears itself
        match names.as_slice() {
            [] => String::new(),
            [a] => format!("{a} is typing…"),
            [a, b] => format!("{a} and {b} are typing…"),
            _ => "Several people are typing…".into(),
        }
    }

    /// TypingIndicator: whether someone else is typing in that channel.
    fn is_typing_in(&self, channel: &str) -> bool {
        let on = self.typing.get(channel).is_some_and(|t| t.iter().any(|(id, at)| *id != self.me_id && at.elapsed() < Duration::from_secs(10)));
        if on { self.ctx.request_repaint_after(Duration::from_secs(1)); } // so it goes away by itself
        on
    }

    /// The right-click menu: reply, quick reactions, copy, and edit/delete for our own messages.
    fn message_menu(&mut self) {
        let Some(m) = &self.menu else { return };
        let (ctx, channel) = (self.ctx.clone(), self.channel.clone().unwrap_or_default());
        let own = m.own;
        let forwarded = self.msgs.get(&channel).is_some_and(|l| l.iter().any(|x| x.id == m.id && x.forwarded));
        let has_video = m.video_link.as_ref().is_some_and(|u| !u.is_empty());
        let mut pick = None;
        let card = menu_card(&ctx, "msg-menu", m.pos, |ui| {
            ui.horizontal(|ui| for e in ["👍", "❤️", "😂", "😮", "😢", "🔥"] {
                let Some(png) = discord::twemoji(e) else { continue };
                if ui.add(egui::Button::image(twemoji_image(e, png).fit_to_exact_size(Vec2::splat(20.0))).frame(false)).clicked() { pick = Some(("react", e)); }
            });
            menu_sep(ui);
            let mut item = |ui: &mut egui::Ui, label: &str, key: &'static str, danger: bool| if menu_item(ui, label, danger) { pick = Some((key, "")); };
            if has_video {
                item(ui, "Open / Download in Browser", "open_video", false);
                item(ui, "Copy Video Link", "copy_video", false);
                menu_sep(ui);
            }
            if own && !forwarded { item(ui, "Edit Message", "edit", false); }
            item(ui, "Reply", "reply", false);
            item(ui, "Forward", "forward", false);
            item(ui, "Pin Message", "pin", false);
            item(ui, "Copy Text", "copy", false);
            menu_sep(ui);
            item(ui, "Copy Message Link", "link", false);
            item(ui, "Copy Message ID", "id", false);
            if own { menu_sep(ui); item(ui, "Delete Message", "delete", true); }
        });
        if let Some((what, emoji)) = pick {
            let (token, tx, c) = (self.token.clone().unwrap(), self.tx.clone(), self.ctx.clone());
            let guild = self.guild_of(&channel).unwrap_or("@me").to_owned();
            let m = self.menu.take().unwrap();
            match what {
                "react" => {
                    let add = !self.msgs.get(&channel).and_then(|l| l.iter().find(|x| x.id == m.id))
                        .is_some_and(|x| x.reactions.iter().any(|r| r.key == emoji && r.me));
                    discord::react(token, channel, m.id, emoji, add, tx, c);
                }
                "open_video" => if let Some(u) = m.video_link { ctx.open_url(egui::OpenUrl::new_tab(u)); }
                "copy_video" => if let Some(u) = m.video_link { ctx.copy_text(u); }
                "reply" => { self.reply_to = Some((m.id, m.author, true)); ctx.memory_mut(|mem| mem.request_focus(composer_id())); }
                "forward" => self.more.switcher = Some(Switcher { forward: Some((channel, m.id)), ..Default::default() }),
                "pin" => discord::pin(token, channel, m.id, tx, c),
                "copy" => ctx.copy_text(markdown::plain(&m.content)),
                "link" => ctx.copy_text(format!("https://discord.com/channels/{guild}/{channel}/{}", m.id)),
                "id" => ctx.copy_text(m.id),
                "edit" => self.start_edit(&channel, &m.id),
                _ => discord::delete_message(token, channel, m.id, tx, c),
            }
        } else if menu_dismissed(&card.response) { self.menu = None; }
    }

    /// The right-click menus for DMs, server channels, servers and people, as in Discord.
    fn ctx_menu_ui(&mut self) {
        let Some(menu) = &self.ctx_menu else { return };
        let (target, confirm, ctx) = (menu.target.clone(), menu.confirm, self.ctx.clone());
        let muted = match &target {
            Target::Dm { id, .. } | Target::Channel { id, .. } => self.settings.muted.contains(id),
            Target::Guild(i) => self.guilds.get(*i).is_some_and(|g| self.settings.muted.contains(&g.id)),
            Target::User { id } => self.settings.muted_users.contains(id), // muted for us in calls
            Target::Me => false,
        };
        let pinned = matches!(&target, Target::Dm { id, .. } if self.settings.pinned_dms.contains(id));
        let mut custom = self.settings.custom_status.clone();
        let mut entered = false; // Enter in the custom status box
        // someone else in our call: their volume, in percent, for the slider
        let mut volume = match &target {
            Target::User { id } if *id != self.me_id && self.joining.as_ref().and_then(|(_, c)| self.in_voice.get(c)).is_some_and(|p| p.contains(id)) =>
                Some(100.0 * self.settings.volumes.get(id).copied().unwrap_or(1.0)),
            _ => None,
        };
        let before = volume;
        let mut settled = false; // the volume slider was let go
        // where we stand with them, for Add / Accept / Cancel / Remove Friend (nothing for ourselves or people we blocked)
        let rel = match &target { Target::User { id } if *id != self.me_id => Some(self.relationships.get(id).copied()), _ => None };
        let owns = matches!(target, Target::Guild(i) if self.guilds.get(i).is_some_and(|g| g.owner == self.me_id));
        // someone in the group DM open now, which we lead: we can remove them (from its call too)
        let kick = match &target {
            Target::User { id } => self.guilds.first().filter(|_| self.guild == 0).and_then(|d| d.channels.iter().find(|c| Some(&c.id) == self.channel.as_ref()))
                .filter(|c| c.owner == self.me_id && c.members.contains(id)).map(|c| c.id.clone()),
            _ => None,
        };
        let mut pick = None;
        let card = menu_card(&ctx, "ctx-menu", menu.pos, |ui| {
            let mut item = |ui: &mut egui::Ui, label: &str, key: &'static str, danger: bool| if menu_item(ui, label, danger) { pick = Some(key); };
            match &target {
                Target::Dm { group, .. } => {
                    item(ui, "Mark as Read", "read", false);
                    menu_sep(ui);
                    if !group { item(ui, "Profile", "profile", false); }
                    item(ui, "Call", "call", false);
                    if self.settings.pin_dms { item(ui, if pinned { "Unpin Conversation" } else { "Pin Conversation" }, "pin_dm", false); }
                    item(ui, if muted { "Unmute Conversation" } else { "Mute Conversation" }, "mute", false);
                    menu_sep(ui);
                    item(ui, if !group { "Close DM" } else if confirm == Some("close") { "Click again to leave" } else { "Leave Group" }, "close", true);
                    menu_sep(ui);
                    if !group { item(ui, "Copy User ID", "copy_user", false); }
                    item(ui, "Copy Channel ID", "copy_id", false);
                }
                Target::Channel { voice, .. } => {
                    if !voice { item(ui, "Mark as Read", "read", false); }
                    item(ui, if muted { "Unmute Channel" } else { "Mute Channel" }, "mute", false);
                    menu_sep(ui);
                    item(ui, "Copy Link", "copy_link", false);
                    item(ui, "Copy Channel ID", "copy_id", false);
                }
                Target::Guild(_) => {
                    item(ui, "Invite People", "invite", false);
                    item(ui, "Server Settings", "server_settings", false);
                    menu_sep(ui);
                    item(ui, "Mark as Read", "read", false);
                    item(ui, if muted { "Unmute Server" } else { "Mute Server" }, "mute", false);
                    menu_sep(ui);
                    if !owns { // Discord doesn't let owners leave their own server
                        menu_sep(ui);
                        item(ui, if confirm == Some("leave") { "Click again to leave" } else { "Leave Server" }, "leave", true);
                    }
                    menu_sep(ui);
                    item(ui, "Copy Server ID", "copy_id", false);
                }
                Target::Me => {
                    for key in ["online", "idle", "dnd", "invisible"] { item(ui, status_label(key), key, false); }
                    menu_sep(ui);
                    ui.label(RichText::new("Custom Status").size(13.0).color(MUTED));
                    let r = ui.add(input(&mut custom, f32::INFINITY).hint_text("What's on your mind?").char_limit(128));
                    entered = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    menu_sep(ui);
                    item(ui, "Profile", "profile", false);
                }
                Target::User { .. } => {
                    item(ui, "Profile", "profile", false);
                    item(ui, "Message", "message", false);
                    item(ui, "Mention", "mention", false);
                    match rel {
                        Some(None) => item(ui, "Add Friend", "friend_add", false),
                        Some(Some(discord::INCOMING)) => item(ui, "Accept Friend Request", "friend_add", false),
                        Some(Some(discord::OUTGOING)) => item(ui, "Cancel Friend Request", "friend_drop", false),
                        Some(Some(discord::FRIEND)) => item(ui, if confirm == Some("friend_drop") { "Click again to remove" } else { "Remove Friend" }, "friend_drop", true),
                        _ => {}
                    }
                    if rel == Some(Some(discord::BLOCKED)) { item(ui, "Unblock", "friend_drop", false); }
                    else if rel.is_some() { item(ui, if confirm == Some("block") { "Click again to block" } else { "Block" }, "block", true); }
                    if let Some(v) = volume.as_mut() {
                        menu_sep(ui);
                        item(ui, if muted { "Unmute" } else { "Mute" }, "local_mute", false); // only for us, like Discord's
                        ui.label(RichText::new("User Volume").size(13.0).color(MUTED));
                        ui.spacing_mut().slider_width = 150.0;
                        let r = ui.add(egui::Slider::new(v, 50.0..=400.0).step_by(1.0).suffix("%"));
                        settled = r.drag_stopped() || (r.changed() && !r.dragged()); // let go, or a click or key: save then
                    }
                    if kick.is_some() {
                        menu_sep(ui);
                        item(ui, if confirm == Some("kick") { "Click again to remove" } else { "Remove From Group" }, "kick", true);
                    }
                    menu_sep(ui);
                    item(ui, "Copy User ID", "copy_user", false);
                }
            }
        });
        if let (Target::User { id }, Some(v)) = (&target, volume.filter(|_| volume != before)) {
            let gain = v / 100.0;
            if gain == 1.0 { self.settings.volumes.remove(id); } else { self.settings.volumes.insert(id.clone(), gain); }
            self.apply_gain(id);
        }
        if settled { self.settings.save(settings_path()); } // once, not on every frame of a drag
        let retyped = custom != self.settings.custom_status;
        self.settings.custom_status = custom;
        if retyped { self.ctx_menu.as_mut().unwrap().confirm = Some("status"); } // to send once the menu closes
        let Some(key) = pick else {
            if entered || menu_dismissed(&card.response) {
                self.ctx_menu = None;
                if retyped || confirm == Some("status") { self.apply_status(); }
            }
            return;
        };
        let unfriending = key == "friend_drop" && rel == Some(Some(discord::FRIEND));
        if (unfriending || key == "block" || key == "leave" || key == "kick" || key == "close" && matches!(target, Target::Dm { group: true, .. })) && confirm != Some(key) { // leaving a server, group or friendship asks twice
            if let Some(m) = &mut self.ctx_menu { m.confirm = Some(key); }
            return;
        }
        self.ctx_menu = None;
        let (token, tx) = (self.token.clone().unwrap_or_default(), self.tx.clone());
        match (key, target) {
            ("read", Target::Dm { id, .. } | Target::Channel { id, .. }) => self.mark_read([&id]),
            ("read", Target::Guild(i)) => {
                let ids: Vec<String> = self.guilds.get(i).map(|g| g.channels.iter().map(|c| c.id.clone()).collect()).unwrap_or_default();
                self.mark_read(&ids);
            }
            ("mute", Target::Dm { id, .. } | Target::Channel { id, .. }) => self.toggle_mute(id),
            ("mute", Target::Guild(i)) => if let Some(id) = self.guilds.get(i).map(|g| g.id.clone()) { self.toggle_mute(id) },
            ("profile", Target::Dm { user: id, .. } | Target::User { id }) => self.open_profile(id),
            ("call", Target::Dm { id, .. }) => { self.switch_guild(0); self.open_channel(id.clone()); self.join_call(None, id); }
            ("close", Target::Dm { id, .. }) => {
                discord::close_channel(token, id.clone(), tx, ctx);
                if let Some(dms) = self.guilds.first_mut() { dms.channels.retain(|c| c.id != id); }
                self.mark_read([&id]);
                if self.channel.as_ref() == Some(&id) { self.channel = None; }
            }
            ("copy_user", Target::Dm { user: id, .. } | Target::User { id }) => ctx.copy_text(id),
            ("copy_id", Target::Dm { id, .. } | Target::Channel { id, .. }) => ctx.copy_text(id),
            ("leave", Target::Guild(i)) => if let Some(g) = self.guilds.get(i) { self.more.expected.insert(g.id.clone()); discord::leave_guild(token, g.id.clone(), tx, ctx) },
            ("copy_id", Target::Guild(i)) => if let Some(g) = self.guilds.get(i) { ctx.copy_text(g.id.clone()) },
            ("invite", Target::Guild(i)) => if let Some(g) = self.guilds.get(i) {
                // to the channel open now if it's in this server, else its first text channel, as Discord does
                let here = self.channel.as_ref().filter(|c| g.channels.iter().any(|x| &x.id == *c && !x.voice)).cloned();
                match here.or_else(|| g.channels.iter().find(|c| !c.voice && !c.name.contains("__hidden__")).map(|c| c.id.clone())) {
                    Some(ch) => {
                        self.invite_box = Some((g.id.clone(), None));
                        discord::create_invite(token, g.id.clone(), ch, tx, ctx);
                    }
                    None => self.invite_box = Some((g.id.clone(), Some(Err("This server has no text channel to invite to".to_owned())))),
                }
            },
            ("server_settings", Target::Guild(i)) => if let Some(g) = self.guilds.get(i) {
                self.server_settings = Some(ServerSettings { guild: g.id.clone(), name: g.name.clone(), nick: String::new(), saved: false });
            },
            ("copy_link", Target::Channel { id, guild, .. }) => ctx.copy_text(format!("https://discord.com/channels/{guild}/{id}")),
            ("message", Target::User { id }) => discord::open_dm(token, id, tx, ctx),
            ("mention", Target::User { id }) => {
                let tag = self.mention_tag(&id);
                let pad = if self.input.is_empty() || self.input.ends_with(char::is_whitespace) { "" } else { " " };
                let at = self.input.len();
                complete_emoji(&mut self.input, &mut self.suggest_pick, &ctx, composer_id(), at, &format!("{pad}{tag} "));
            }
            ("friend_add", Target::User { id }) => discord::set_relationship(token, id, Some(discord::FRIEND), tx, ctx), // sends a request, or accepts theirs
            ("friend_drop", Target::User { id }) => { self.more.expected.insert(id.clone()); discord::set_relationship(token, id, None, tx, ctx) }
            ("block", Target::User { id }) => { self.more.expected.insert(id.clone()); discord::set_relationship(token, id, Some(discord::BLOCKED), tx, ctx) }
            ("pin_dm", Target::Dm { id, .. }) => {
                match self.settings.pinned_dms.iter().position(|p| *p == id) { Some(i) => { self.settings.pinned_dms.remove(i); } None => self.settings.pinned_dms.push(id) }
                self.settings.save(settings_path());
            }
            (status @ ("online" | "idle" | "dnd" | "invisible"), Target::Me) => { self.settings.status = status.to_owned(); self.apply_status(); }
            ("profile", Target::Me) => {
                if retyped || confirm == Some("status") { self.apply_status(); }
                self.open_profile(self.me_id.clone());
            }
            ("kick", Target::User { id }) => if let Some(ch) = kick {
                // Discord sends no recipient event we handle: drop them from our copy now
                if let Some(c) = self.guilds.first_mut().and_then(|d| d.channels.iter_mut().find(|c| c.id == ch)) { c.members.retain(|m| *m != id); }
                discord::remove_recipient(token, ch, id, tx, ctx);
            },
            ("local_mute", Target::User { id }) => {
                if muted { self.settings.muted_users.retain(|m| *m != id); } else { self.settings.muted_users.push(id.clone()); }
                self.apply_gain(&id);
                self.settings.save(settings_path());
            }
            _ => {}
        }
    }

    /// Our status or custom status was changed: kept, shown and sent.
    fn apply_status(&mut self) {
        self.settings.save(settings_path());
        if self.settings.status.is_empty() && self.settings.custom_status.is_empty() { // only just cleared
            let status = self.presence.get(&self.me_id).map_or("online".to_owned(), |p| p.status.clone());
            self.gateway(discord::presence_cmd(&status, ""));
            if let Some(p) = self.presence.get_mut(&self.me_id) { p.activity.clear(); }
        }
        self.send_presence(true);
    }

    fn remember_authors(&mut self, list: &[Msg]) {
        for m in list {
            if !m.username.is_empty() { self.usernames.insert(m.author_id.clone(), m.username.clone()); }
            self.users.entry(m.author_id.clone()).or_insert_with(|| (m.author.clone(), m.avatar.clone()));
        }
    }

    /// `@username` when we know their handle, else `<@id>` so mentioning still works.
    fn mention_tag(&self, id: &str) -> String {
        match self.usernames.get(id).filter(|u| !u.is_empty()) {
            Some(u) => format!("@{u}"),
            None => format!("<@{id}>"),
        }
    }

    /// Opens one of our messages for editing, right where it is, with the cursor at its end.
    fn start_edit(&mut self, ch: &str, id: &str) {
        let Some(m) = self.msgs.get(ch).and_then(|l| l.iter().find(|m| m.id == id)) else { return };
        // custom emoji by name, unless sending that wouldn't give the same message back (one in a code block)
        let customs = self.customs();
        let named = customs.iter().fold(m.raw.clone(), |t, (name, code)| t.replace(code, &format!(":{name}:")));
        let mut text = self.raw_to_editable(if shortcodes::expand(&named, &customs) == m.raw { &named } else { &m.raw });
        self.editing.insert(ch.to_owned(), Edit { msg: id.to_owned(), start: text.clone(), text: text.clone() });
        egui::text_edit::TextEditState::default().store(&self.ctx, edit_id(id));
        let at = text.len();
        complete_emoji(&mut text, &mut self.suggest_pick, &self.ctx, edit_id(id), at, "");
    }

    /// Enter in the edit box. It stays open until Discord has the change (Ev::Edited), so a failed one loses nothing.
    fn save_edit(&mut self, ch: &str) {
        let Some(e) = self.editing.get(ch) else { return };
        if e.text.trim() == e.start.trim() { return self.end_edit(ch); }
        let text = self.outgoing(ch, &e.text);
        let files = self.msgs.get(ch).and_then(|l| l.iter().find(|m| m.id == e.msg)).is_some_and(|m| m.attachments > 0);
        if text.trim().is_empty() && !files { self.delete_box = Some((ch.to_owned(), e.msg.clone())); } // nothing left: delete it?
        else { discord::edit_message(self.token.clone().unwrap_or_default(), ch.to_owned(), e.msg.clone(), text, self.tx.clone(), self.ctx.clone()); }
    }

    /// Closes the channel's edit box and goes back to the message box, unless something else was clicked meanwhile.
    fn end_edit(&mut self, ch: &str) {
        let Some(e) = self.editing.remove(ch) else { return };
        if self.channel.as_deref() != Some(ch) { return; }
        self.ctx.memory_mut(|m| if m.focused().is_none_or(|f| f == edit_id(&e.msg)) { m.request_focus(composer_id()); });
    }

    /// Typing (and Enter) mustn't reach the chat underneath whatever covers it.
    fn blur_chat(&self) {
        self.ctx.memory_mut(|m| {
            m.surrender_focus(composer_id());
            for e in self.editing.values() { m.surrender_focus(edit_id(&e.msg)); }
        });
    }

    /// The custom emoji we can type by name here: (name, code), this server's first.
    fn customs(&self) -> Vec<shortcodes::Custom<'_>> {
        let mut customs: Vec<shortcodes::Custom> = Vec::new();
        let fake = self.settings.fake_nitro;
        let emoji_guilds = self.guilds.get(self.guild).filter(|_| self.guild != 0).map(|g| (g, true)).into_iter()
            .chain(self.guilds.iter().enumerate().filter(|(i, _)| (self.nitro || fake) && *i != 0 && *i != self.guild).map(|(_, g)| (g, false)));
        for (g, local) in emoji_guilds {
            for e in &g.emojis {
                if !self.nitro && !fake && (!local || e.animated) { continue; }
                if !customs.iter().any(|(n, _)| *n == e.name.as_str()) { customs.push((e.name.as_str(), e.code.as_str())); }
            }
        }
        customs
    }

    /// Typed text as Discord wants it: emoji and mentions written out, and what the plugins do to it.
    fn outgoing(&self, ch: &str, raw: &str) -> String {
        let mut text = shortcodes::expand(raw.trim_end(), &self.customs()); // :smile: -> 😄
        if self.settings.fake_nitro && !self.nitro {
            let local = self.guilds.get(self.guild).filter(|_| self.guild != 0);
            text = discord::fake_nitro_rewrite(&text, |id, anim| !anim && local.is_some_and(|g| g.emojis.iter().any(|e| e.id == id)));
        }
        if text.contains('@') { text = expand_mentions(&text, &mention_lookup(&self.mention_candidates(ch), &self.usernames, &self.users)); } // @username -> <@id>
        if self.settings.clear_urls { text = plugins::clear_urls(&text); }
        text
    }

    /// Autocomplete for a text box ending in `@user` or `:smi`. Call before the box draws: the keys for it (up and down
    /// move, Tab or Enter picks, Escape hides it) are taken first. `suggest_popup` then shows what this returns.
    fn suggest_keys(&mut self, ui: &egui::Ui, ch: &str, id: egui::Id, text: &mut String) -> Option<Suggest> {
        if !ui.memory(|m| m.has_focus(id)) { return None; }
        if *text != self.suggest_hidden { self.suggest_hidden.clear(); }
        let people = if text.contains('@') { self.mention_candidates(ch) } else { Vec::new() }; // only needed for @names
        let s = match suggest_mentions(text, &people, 8) {
            Some((at, list)) => Some(Suggest { at, people: list.into_iter().map(|i| people[i].clone()).collect(), emoji: Vec::new() }),
            None => shortcodes::suggest(text, &self.customs(), 8).map(|(at, emoji)| Suggest { at, people: Vec::new(), emoji }),
        };
        let Some(s) = s.filter(|_| self.suggest_hidden.is_empty()) else { self.suggest_pick = 0; return None; };
        let n = s.people.len() + s.emoji.len();
        let key = |k| ui.input_mut(|i| i.consume_key(Modifiers::NONE, k));
        if key(Key::Escape) { self.suggest_hidden = text.clone(); return None; }
        if key(Key::ArrowDown) { self.suggest_pick = (self.suggest_pick + 1) % n; }
        if key(Key::ArrowUp) { self.suggest_pick = (self.suggest_pick + n - 1) % n; }
        self.suggest_pick = self.suggest_pick.min(n - 1);
        if key(Key::Tab) || key(Key::Enter) {
            let insert = s.insert(self.suggest_pick);
            complete_emoji(text, &mut self.suggest_pick, ui.ctx(), id, s.at, &insert);
            return None;
        }
        Some(s)
    }

    /// The suggestions float just above the box, over the messages (as Discord's do): nothing shifts or jumps.
    /// Below it instead for an edit near the top, where they'd cover what's being typed.
    fn suggest_popup(&mut self, ui: &egui::Ui, s: Option<Suggest>, id: egui::Id, text: &mut String, bx: Rect) {
        let Some(s) = s else { return };
        // while it's open Escape is the popup's, not egui's way out of the box
        ui.memory_mut(|m| m.set_focus_lock_filter(id, egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true }));
        let q = text.get(s.at + 1..).unwrap_or_default(); // the box may have changed it since
        let screen = ui.ctx().content_rect();
        let (at, pivot) = if bx.top() - screen.top() >= screen.bottom() - bx.bottom() { (bx.left_top() - vec2(0.0, 6.0), Align2::LEFT_BOTTOM) } else { (bx.left_bottom() + vec2(0.0, 6.0), Align2::LEFT_TOP) };
        let mut clicked = None;
        egui::Area::new(egui::Id::unique("suggest")).fade_in(false).order(egui::Order::Foreground)
            .fixed_pos(at).pivot(pivot).show(ui.ctx(), |ui| {
                Frame::new().fill(MENU).stroke(Stroke::new(1.0, BORDER)).corner_radius(8).inner_margin(6).show(ui, |ui| {
                    ui.set_width(bx.width() - 12.0);
                    let mut row = |ui: &mut egui::Ui, i: usize, h: f32| {
                        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::click());
                        if i == self.suggest_pick || resp.hovered() { ui.painter().rect_filled(rect, 4.0, SELECTED); }
                        if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() { clicked = Some(i); }
                        rect
                    };
                    if s.emoji.is_empty() { field_label(ui, &if q.is_empty() { "MEMBERS".into() } else { format!("MEMBERS MATCHING @{q}") }); }
                    else { field_label(ui, &format!("EMOJI MATCHING :{q}")); }
                    for (i, m) in s.people.iter().enumerate() {
                        let rect = row(ui, i, 34.0);
                        let mut row_ui = ui.new_child(UiBuilder::new().max_rect(rect.shrink2(vec2(6.0, 0.0))).layout(egui::Layout::left_to_right(egui::Align::Center)));
                        avatar(&mut row_ui, &m.name, &m.avatar, 24.0, None, MENU);
                        row_ui.add_space(2.0);
                        row_ui.label(RichText::new(&m.name).size(14.5).color(TEXT));
                        if !m.username.is_empty() && m.username != m.name {
                            row_ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(RichText::new(format!("@{}", m.username)).size(13.0).color(MUTED));
                            });
                        }
                    }
                    for (i, s) in s.emoji.iter().enumerate() {
                        let rect = row(ui, i, 32.0);
                        let pic = Rect::from_center_size(rect.left_center() + vec2(18.0, 0.0), Vec2::splat(22.0));
                        let image = match &s.glyph {
                            Some(g) => discord::twemoji(g).map(|png| twemoji_image(g, png)),
                            None => self.guilds.get(self.guild).filter(|_| self.guild != 0)
                                .and_then(|g| g.emojis.iter().find(|e| e.name == s.name))
                                .or_else(|| self.guilds.iter().skip(1).flat_map(|g| &g.emojis).find(|e| e.name == s.name))
                                .map(|e| egui::Image::new(e.url.clone())),
                        };
                        if let Some(image) = image { image.paint_at(ui, pic); }
                        ui.painter().text(rect.left_center() + vec2(40.0, 0.0), Align2::LEFT_CENTER, format!(":{}:", s.name), FontId::proportional(15.0), TEXT);
                    }
                });
            });
        if let Some(i) = clicked { complete_emoji(text, &mut self.suggest_pick, ui.ctx(), id, s.at, &s.insert(i)); }
    }

    /// Turns `<@id>` mentions in a message being edited into `@username` when we know their handle.
    fn raw_to_editable(&self, raw: &str) -> String {
        let mut out = String::with_capacity(raw.len());
        let mut rest = raw;
        while let Some(open) = rest.find("<@") {
            out.push_str(&rest[..open]);
            let after = &rest[open + 2..];
            let digits_start = usize::from(after.starts_with('!'));
            if let Some(close) = after[digits_start..].find('>') {
                let id = &after[digits_start..digits_start + close];
                if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
                    if let Some(u) = self.usernames.get(id).filter(|u| !u.is_empty()) {
                        out.push('@');
                        out.push_str(u);
                        rest = &after[digits_start + close + 1..];
                        continue;
                    }
                }
            }
            out.push_str("<@");
            rest = after;
        }
        out.push_str(rest);
        out
    }

    /// People who can be `@` mentioned in the open channel (server members, recent chatters, voice, DM participants).
    fn mention_candidates(&self, ch: &str) -> Vec<MentionCandidate> {
        let mut out: Vec<MentionCandidate> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut add = |id: String, name: String, username: String, avatar: String| {
            if id.is_empty() || !seen.insert(id.clone()) { return; }
            let username = if username.is_empty() { self.usernames.get(&id).cloned().unwrap_or_default() } else { username };
            out.push(MentionCandidate { id, name, username, avatar });
        };
        if let Some(g) = self.guilds.get(self.guild) {
            if self.guild > 0 {
                if let Some(list) = self.member_lists.get(&g.id) {
                    for item in list {
                        if let discord::ListItem::Member { id, name, username, avatar, .. } = item {
                            add(id.clone(), name.clone(), username.clone(), avatar.clone());
                        }
                    }
                }
                for vc in g.channels.iter().filter(|c| c.voice) {
                    if let Some(ids) = self.in_voice.get(&vc.id) {
                        for id in ids {
                            let (name, avatar) = self.person(id);
                            add(id.clone(), name, String::new(), avatar);
                        }
                    }
                }
            } else if let Some(c) = g.channels.iter().find(|c| c.id == ch) {
                if !c.user_id.is_empty() {
                    let (name, avatar) = self.person(&c.user_id);
                    add(c.user_id.clone(), name, String::new(), avatar);
                }
                for id in &c.members {
                    let (name, avatar) = self.person(id);
                    add(id.clone(), name, String::new(), avatar);
                }
            }
        }
        if let Some(list) = self.msgs.get(ch) {
            for m in list.iter().rev() {
                add(m.author_id.clone(), m.author.clone(), m.username.clone(), m.avatar.clone());
            }
        }
        out
    }

    /// True when a modal, popup, menu, or fullscreen overlay is on top and owns the Escape key.
    fn overlay_open(&self) -> bool {
        self.more.search.is_some() || self.more.switcher.is_some() || self.menu.is_some() || self.ctx_menu.is_some() || self.picker.is_some() || self.pins.is_some()
            || self.profile.is_some() || self.viewer.is_some() || self.video_fullscreen.is_some() || self.show_settings
            || self.join_box.is_some() || self.too_big || self.delete_box.is_some() || self.invite_box.is_some() || self.server_settings.is_some() || self.go_live.is_some()
    }

    fn name_all(&self, list: &mut [Msg]) {
        for m in list { self.name_channels(&mut m.content); }
    }

    /// `<#id>` becomes #channel-name for channels we know.
    fn name_channels(&self, text: &mut String) {
        name_channels_in(&self.guilds, text);
    }

    /// In-app picture viewer: the image as large as fits, over a dimmed window. Click outside or Esc closes.
    fn viewer_ui(&mut self) {
        let Some((url, link)) = self.viewer.clone() else { return };
        let ctx = self.ctx.clone();
        let modal = dialog("viewer").frame(Frame::NONE).show(&ctx, |ui| {
            let max = ctx.content_rect().size() * vec2(0.9, 0.82);
            ui.add(egui::Image::new(url.as_str()).fit_to_exact_size(max).maintain_aspect_ratio(true).corner_radius(6));
            ui.horizontal(|ui| {
                if ui.link(RichText::new("Open in browser").color(TEXT)).clicked() { ctx.open_url(egui::OpenUrl::new_tab(&link)); }
                if ui.link(RichText::new("Copy link").color(TEXT)).clicked() { ctx.copy_text(link.clone()); }
            });
        });
        if modal.should_close() { self.viewer = None; }
    }

    fn open_profile(&mut self, id: String) {
        if id.is_empty() { return; }
        self.profile = Some((id.clone(), None));
        discord::fetch_profile(self.token.clone().unwrap(), id, self.tx.clone(), self.ctx.clone());
    }

    /// Profile card: banner, picture with status, names, badges, bio, member-since, mutual servers, connections.
    fn profile_ui(&mut self) {
        let Some((id, data)) = &self.profile else { return };
        let ctx = self.ctx.clone();
        let (mut message, mut view) = (false, None);
        let status = self.presence.get(id).map(|p| p.status.clone());
        let modal = dialog("profile").frame(Frame::new().fill(RAIL).corner_radius(12)).show(&ctx, |ui| {
            const W: f32 = 340.0;
            ui.set_width(W);
            let Some(p) = data else {
                ui.add_space(60.0);
                ui.vertical_centered(|ui| ui.spinner());
                ui.add_space(60.0);
                return;
            };
            // banner: picture, colour, or the accent
            let (banner, br) = ui.allocate_exact_size(vec2(W, 120.0), Sense::click());
            let color = p.color.map_or(ACCENT.linear_multiply(0.6), |c| Color32::from_rgb((c >> 16) as u8, (c >> 8) as u8, c as u8));
            ui.painter().rect_filled(banner, CornerRadius { nw: 12, ne: 12, sw: 0, se: 0 }, color);
            if !p.banner.is_empty() {
                egui::Image::new(p.banner.as_str()).corner_radius(CornerRadius { nw: 12, ne: 12, sw: 0, se: 0 }).paint_at(ui, banner);
                if self.settings.view_icons && br.on_hover_text("View banner").clicked() { view = Some(big(&p.banner)); }
            }
            // picture overlapping the banner, ringed in the card colour
            let pic = Rect::from_center_size(egui::pos2(banner.left() + 56.0, banner.bottom()), Vec2::splat(84.0));
            ui.painter().circle_filled(pic.center(), 48.0, RAIL);
            paint_avatar(ui, pic, &p.name, &p.avatar, status.as_deref(), RAIL);
            if self.settings.view_icons && ui.interact(pic, ui.scope_id().with("profile-pic"), Sense::click()).on_hover_text("View picture").clicked() {
                view = Some(big(&p.avatar));
            }
            Frame::new().inner_margin(Margin { left: 16, right: 16, top: 48, bottom: 16 }).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            rich_text(ui, &p.name, 20.0, false, |t| RichText::new(t).size(20.0).strong().color(TEXT));
                            if let Some(f) = self.call_flags(&p.id) { voice_icons(ui, f); } // in a call, muted or deafened
                        });
                        let mut handle = format!("@{}", p.username);
                        if !p.pronouns.is_empty() { handle = format!("{handle} · {}", p.pronouns); }
                        ui.label(RichText::new(handle).color(MUTED));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| for (about, icon) in p.badges.iter().rev() {
                        ui.add(egui::Image::new(icon.as_str()).fit_to_exact_size(Vec2::splat(20.0))).on_hover_text(about);
                    });
                });
                ui.add_space(8.0);
                Frame::new().fill(SIDEBAR).corner_radius(8).inner_margin(12).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if !p.bio.is_empty() {
                        field_label(ui, "ABOUT ME");
                        message_text(ui, &p.id, &p.bio, 14.0, TEXT, self.settings.time_24h, |_| {});
                        ui.add_space(8.0);
                    }
                    field_label(ui, "MEMBER SINCE");
                    ui.label(RichText::new(chrono::DateTime::from_timestamp(p.since, 0).map_or(String::new(), |d| d.format("%b %d, %Y").to_string())).color(TEXT));
                    if !p.mutual.is_empty() {
                        ui.add_space(8.0);
                        field_label(ui, &format!("MUTUAL SERVERS — {}", p.mutual.len()));
                        ui.horizontal_wrapped(|ui| for gid in &p.mutual {
                            if let Some(g) = self.guilds.iter().find(|g| g.id == *gid) {
                                let pic = egui::Image::new(g.icon.as_str()).fit_to_exact_size(Vec2::splat(24.0)).corner_radius(8);
                                if g.icon.is_empty() { ui.label(RichText::new(initials(&g.name)).small()) } else { ui.add(pic) }.on_hover_text(&g.name);
                            }
                        });
                    }
                    if !p.accounts.is_empty() {
                        ui.add_space(8.0);
                        field_label(ui, "CONNECTIONS");
                        for (service, name) in &p.accounts {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(capitalise(service)).small().color(MUTED));
                                ui.label(RichText::new(name).color(TEXT));
                            });
                        }
                    }
                });
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if p.id != self.me_id && ui.add(egui::Button::new(RichText::new("Message").strong().color(Color32::WHITE)).fill(ACCENT)).clicked() { message = true; }
                    if ui.button("Copy user ID").clicked() { ctx.copy_text(p.id.clone()); }
                });
            });
        });
        if let Some(v) = view { self.viewer = Some((v.clone(), v)); }
        if message {
            let id = id.clone();
            self.profile = None;
            discord::open_dm(self.token.clone().unwrap(), id, self.tx.clone(), self.ctx.clone());
        } else if modal.should_close() && self.viewer.is_none() { self.profile = None; }
    }

    /// Discord's Friends page: Online, All, Pending (accept, ignore or cancel requests) and Add Friend (send one).
    fn friends_ui(&mut self, ui: &mut egui::Ui) {
        use discord::{FRIEND, INCOMING, OUTGOING};
        let pending = self.relationships.values().filter(|&&t| t == INCOMING).count();
        let mut act: Option<(&'static str, String)> = None;
        Frame::new().inner_margin(Margin::symmetric(24, 16)).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let (back, mut chosen) = (ui.painter().add(egui::Shape::Noop), None);
                for (i, name) in ["Online", "All", "Pending"].into_iter().enumerate() {
                    let on = self.friends_tab == i;
                    let r = tab_button(ui, name, on);
                    if on { chosen = Some(r.rect); }
                    if r.clicked() { self.friends_tab = i; }
                    if i == 2 && pending > 0 { // Discord's red count on Pending
                        let (b, _) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
                        mention_badge(ui, egui::Id::unique("pending-tab"), b.center(), pending as u32, MAIN);
                    }
                }
                thumb(ui, back, "friends", chosen);
                let add = self.friends_tab == 3;
                let r = ui.add(egui::Button::new(RichText::new("Add Friend").size(15.0).strong().color(if add { ONLINE } else { Color32::WHITE }))
                    .fill(if add { Color32::TRANSPARENT } else { ONLINE }).corner_radius(4).min_size(vec2(0.0, 28.0)));
                if r.clicked() { self.friends_tab = 3; }
            });
            ui.add_space(12.0);
            divider(ui);
            ui.add_space(16.0);
            ui.multiply_opacity(appear(ui, "friends", self.friends_tab));
            if self.friends_tab == 3 {
                ui.label(RichText::new("ADD FRIEND").size(16.0).strong().color(TEXT));
                ui.label(RichText::new("You can add friends with their Discord username.").size(14.0).color(MUTED));
                ui.add_space(14.0);
                let edge = match &self.friend_result { Some(Ok(_)) => ONLINE, Some(Err(_)) => DELETED, None => BORDER };
                let ready = !self.friend_name.trim().trim_start_matches('@').is_empty();
                let mut send = false;
                Frame::new().fill(RAIL).stroke(Stroke::new(1.0, edge)).corner_radius(8).inner_margin(Margin::symmetric(12, 8)).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let w = (ui.available_width() - 190.0).max(120.0);
                        let r = ui.add(input(&mut self.friend_name, w).hint_text("Username").font(FontId::proportional(16.0)).background_color(RAIL));
                        if r.changed() { self.friend_result = None; }
                        send |= ready && r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            send |= ui.add_enabled(ready, egui::Button::new(RichText::new("Send Friend Request").strong().color(Color32::WHITE))
                                .fill(ACCENT).min_size(vec2(170.0, 32.0))).clicked();
                        });
                    });
                });
                if let Some(r) = &self.friend_result {
                    let (text, color) = match r { Ok(t) => (t, ONLINE), Err(t) => (t, DELETED) };
                    ui.add_space(6.0);
                    ui.label(RichText::new(text).size(14.0).color(color));
                }
                if send {
                    self.friend_result = None;
                    discord::send_friend_request(self.token.clone().unwrap_or_default(), self.friend_name.clone(), self.tx.clone(), self.ctx.clone());
                }
                return;
            }
            let tab = self.friends_tab;
            let online = |id: &str| self.presence.get(id).is_some_and(|p| p.status != "offline");
            let mut people: Vec<(String, u8)> = self.relationships.iter()
                .filter(|&(id, &t)| match tab { 0 => t == FRIEND && online(id), 1 => t == FRIEND, _ => t == INCOMING || t == OUTGOING })
                .map(|(id, &t)| (id.clone(), t)).collect();
            people.sort_by_cached_key(|(id, t)| (*t != INCOMING, self.person(id).0.to_lowercase())); // incoming first, then by name
            field_label(ui, &format!("{} — {}", ["ONLINE", "ALL FRIENDS", "PENDING"][tab], people.len()));
            ui.add_space(8.0);
            if people.is_empty() {
                ui.add_space(60.0);
                let empty = ["No one's around right now.", "No friends yet. Add some with Add Friend!", "There are no pending friend requests."][tab];
                ui.vertical_centered(|ui| ui.label(RichText::new(empty).size(15.0).color(MUTED)));
                return;
            }
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| for (id, t) in &people {
                let (name, pic) = self.person(id);
                let st = self.presence.get(id).map_or("offline", |p| p.status.as_str());
                divider(ui);
                ui.horizontal(|ui| {
                    ui.set_min_height(60.0);
                    if avatar(ui, &name, &pic, 32.0, Some(st), MAIN).clicked() { act = Some(("profile", id.clone())); }
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.add_space(10.0);
                        rich_text(ui, &name, 16.0, false, |x| RichText::new(x).strong().size(16.0).color(TEXT));
                        let sub = match *t {
                            INCOMING => "Incoming Friend Request".to_owned(),
                            OUTGOING => "Outgoing Friend Request".to_owned(),
                            _ => self.presence.get(id).filter(|p| !p.activity.is_empty()).map_or(status_label(st).to_owned(), |p| p.activity.clone()),
                        };
                        ui.add(egui::Label::new(RichText::new(sub).size(13.0).color(MUTED)).truncate());
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| match *t {
                        INCOMING => {
                            if round_button(ui, "✕", DELETED, "Ignore") { act = Some(("drop", id.clone())); }
                            if round_button(ui, "✔", ONLINE, "Accept") { act = Some(("accept", id.clone())); }
                        }
                        OUTGOING => if round_button(ui, "✕", DELETED, "Cancel") { act = Some(("drop", id.clone())); },
                        _ => {
                            if self.unfriend.as_deref() == Some(id.as_str()) { // asked once already: say what it does
                                if ui.add(egui::Button::new(RichText::new("Remove Friend").strong().color(Color32::WHITE)).fill(DELETED).min_size(vec2(0.0, 32.0))).clicked() {
                                    act = Some(("drop", id.clone()));
                                }
                            } else if round_button(ui, "✕", DELETED, "Remove Friend") { act = Some(("confirm", id.clone())); }
                            if round_button(ui, "message", TEXT, "Message") { act = Some(("message", id.clone())); }
                        }
                    });
                });
            });
        });
        let Some((what, id)) = act else { return };
        let (token, tx, ctx) = (self.token.clone().unwrap_or_default(), self.tx.clone(), self.ctx.clone());
        match what {
            "accept" => discord::set_relationship(token, id, Some(discord::FRIEND), tx, ctx),
            "drop" => { self.unfriend = None; self.more.expected.insert(id.clone()); discord::set_relationship(token, id, None, tx, ctx) }
            "confirm" => self.unfriend = Some(id),
            "message" => discord::open_dm(token, id, tx, ctx),
            _ => self.open_profile(id),
        }
    }

    /// User Settings, laid out like Discord's: a full-window page, grouped tabs on the left, the page on the right.
    fn settings_ui(&mut self) {
        if !self.show_settings { return; }
        let (ctx, before) = (self.ctx.clone(), self.settings.clone());
        let (mut close, mut log_out) = (ctx.input(|i| i.key_pressed(Key::Escape)) && self.ctx_menu.is_none() && self.menu.is_none(), false);
        self.blur_chat(); // typing (and Enter) mustn't reach the chat underneath
        const NAV: [(&str, &[(usize, &str)]); 3] = [
            ("USER SETTINGS", &[(0, "My Account")]),
            ("APP SETTINGS", &[(1, "Appearance"), (2, "Voice & Video"), (3, "Notifications"), (4, "Privacy & Safety"), (6, "Windows Settings")]),
            ("DANCORD", &[(5, "Plugins")]),
        ];
        let screen = ctx.content_rect();
        let side_w = ((screen.width() - 780.0) / 2.0).max(218.0); // the tabs hug the page, as in Discord
        let side = Rect::from_min_max(screen.min, egui::pos2(screen.left() + side_w, screen.bottom()));
        let page_left = side.right() + 40.0;
        let page = Rect::from_min_max(egui::pos2(page_left, screen.top() + 60.0), egui::pos2((page_left + 740.0).min(screen.right() - 90.0), screen.bottom()));
        egui::Area::new(egui::Id::unique("settings")).fade_in(false).fixed_pos(screen.min).order(egui::Order::Foreground).show(&ctx, |ui| {
            ui.set_min_size(screen.size());
            ui.painter().rect_filled(screen, 0.0, MAIN);
            ui.painter().rect_filled(side, 0.0, RAIL);
            // tabs
            ui.scope_builder(egui::UiBuilder::new().max_rect(Rect::from_min_max(egui::pos2((side.right() - 218.0).max(side.left()), side.top() + 60.0), side.max).shrink2(vec2(6.0, 0.0))), |ui| {
                ScrollArea::vertical().id_salt("settings-nav").show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    let back = ui.painter().add(egui::Shape::Noop);
                    for (header, tabs) in NAV {
                        ui.add_space(6.0);
                        ui.label(RichText::new(header).size(12.0).strong().color(MUTED));
                        ui.add_space(2.0);
                        for &(i, name) in tabs {
                            let on = self.settings_tab == i;
                            let r = nav_item(ui, name, on, false);
                            if on { thumb(ui, back, "settings", Some(r.rect)); }
                            if r.clicked() { self.settings_tab = i; }
                        }
                        ui.add_space(6.0);
                        divider(ui);
                    }
                    if nav_item(ui, "Log Out", false, true).clicked() { log_out = true; }
                    ui.add_space(6.0);
                    divider(ui);
                    ui.label(RichText::new(format!("Dancord {} ({})", env!("CARGO_PKG_VERSION"), std::env::consts::OS)).size(12.0).color(MUTED));
                    if ui.link(RichText::new("Check for Updates").size(13.0)).clicked() {
                        self.update_note = Some("Checking…".into());
                        update::check(true, self.tx.clone(), self.ctx.clone());
                    }
                    if let Some(n) = &self.update_note { ui.label(RichText::new(n).size(12.0).color(MUTED)); }
                });
            });
            // close button: a ringed ✕ with ESC under it
            let x = egui::pos2(page.right() + 40.0, page.top() + 18.0);
            let r = ui.interact(Rect::from_center_size(x, Vec2::splat(36.0)), ui.scope_id().with("settings-close"), Sense::click());
            let c = if r.hovered() { TEXT } else { MUTED };
            ui.painter().circle_stroke(x, 17.0, Stroke::new(2.0, c));
            ui.painter().text(x, Align2::CENTER_CENTER, "✕", FontId::proportional(16.0), c);
            ui.painter().text(x + vec2(0.0, 30.0), Align2::CENTER_CENTER, "ESC", FontId::proportional(13.0), MUTED);
            close |= r.clicked();
            // the page
            ui.scope_builder(egui::UiBuilder::new().max_rect(page), |ui| {
                ui.multiply_opacity(appear(ui, "settings", self.settings_tab));
                ScrollArea::vertical().id_salt("settings-page").auto_shrink(false).show(ui, |ui| {
                    ui.set_max_width(page.width());
                    let title = NAV.iter().flat_map(|(_, t)| t.iter()).find(|(i, _)| *i == self.settings_tab).map_or("", |(_, n)| *n);
                    ui.label(RichText::new(title).size(20.0).strong().color(TEXT));
                    ui.add_space(20.0);
                    ui.push_id(self.settings_tab, |ui| log_out |= self.settings_page(ui)); // else the next page's first switch is this one's, and slides
                    ui.add_space(60.0);
                });
            });
        });
        if close { self.show_settings = false; }
        if self.settings != before {
            if self.settings.zoom != before.zoom { ctx.set_zoom_factor(self.settings.zoom); }
            if let Some(c) = &self.call {
                c.gate.store(self.settings.mic_gate.to_bits(), Ordering::Relaxed);
                c.input_gain.store(self.settings.input_volume.to_bits(), Ordering::Relaxed);
                c.output_gain.store(self.settings.output_volume.to_bits(), Ordering::Relaxed);
                c.echo.store(self.settings.echo_cancellation, Ordering::Relaxed);
            }
            if let Some(c) = self.watching.as_ref().and_then(|w| w.conn.as_ref()) { // Output Volume scales a stream's sound too
                c.output_gain.store((self.settings.stream_volume * self.settings.output_volume).to_bits(), Ordering::Relaxed);
            }
            self.settings.save(settings_path());
        }
        if log_out { self.log_out(); }
    }

    /// The open settings tab's contents; true when Log Out was clicked.
    fn settings_page(&mut self, ui: &mut egui::Ui) -> bool {
        let mut log_out = false;
        let s = &mut self.settings;
        match self.settings_tab {
            0 => { // My Account: Discord's profile card
                Frame::new().fill(RAIL).corner_radius(8).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let (banner, _) = ui.allocate_exact_size(vec2(ui.available_width(), 100.0), Sense::hover());
                    ui.painter().rect_filled(banner, CornerRadius { nw: 8, ne: 8, sw: 0, se: 0 }, ACCENT);
                    let pic = Rect::from_min_size(egui::pos2(banner.left() + 16.0, banner.bottom() - 40.0), Vec2::splat(80.0));
                    ui.painter().circle_filled(pic.center(), 46.0, RAIL);
                    let mine = self.presence.get(&self.me_id).map_or("online", |p| p.status.as_str());
                    paint_avatar(ui, pic, &self.me, &self.me_avatar, Some(mine), RAIL);
                    ui.horizontal(|ui| {
                        ui.add_space(112.0);
                        rich_text(ui, &self.me, 20.0, false, |t| RichText::new(t).size(20.0).strong().color(TEXT));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_space(16.0);
                            if ui.add(egui::Button::new(RichText::new("Copy User ID").color(TEXT)).fill(SELECTED).min_size(vec2(0.0, 32.0))).clicked() {
                                ui.ctx().copy_text(self.me_id.clone());
                            }
                        });
                    });
                    ui.add_space(16.0);
                });
                ui.add_space(40.0);
                divider(ui);
                ui.add_space(20.0);
                field_label(ui, "LOG OUT");
                ui.label(RichText::new("Forgets the saved login on this computer.").size(14.0).color(MUTED));
                ui.add_space(8.0);
                if ui.add(egui::Button::new(RichText::new("Log Out").strong().color(Color32::WHITE)).fill(DELETED).min_size(vec2(96.0, 32.0))).clicked() {
                    log_out = true;
                }
            }
            1 => {
                field_label(ui, "MESSAGE DISPLAY");
                ui.add_space(4.0);
                if radio_row(ui, !s.compact, "Cozy: modern, beautiful, and easy on your eyes.") { s.compact = false; }
                if radio_row(ui, s.compact, "Compact: fit more messages on screen at one time.") { s.compact = true; }
                ui.add_space(20.0);
                divider(ui);
                ui.add_space(20.0);
                field_label(ui, "ZOOM LEVEL");
                // the zoom applies on release: rescaling mid-drag moves the slider under the mouse
                let mut z = self.zoom_draft.unwrap_or(s.zoom);
                ui.spacing_mut().slider_width = (ui.available_width() - 70.0).min(500.0);
                let r = ui.add(egui::Slider::new(&mut z, 0.7..=1.6).step_by(0.05).custom_formatter(|z, _| format!("{:.0}%", z * 100.0)));
                if r.dragged() { self.zoom_draft = Some(z); }
                else if r.drag_stopped() || r.changed() { s.zoom = z; self.zoom_draft = None; }
                ui.label(RichText::new("You can also change the zoom with Ctrl + and Ctrl −.").size(14.0).color(MUTED));
                ui.add_space(20.0);
                divider(ui);
                ui.add_space(20.0);
                switch_row(ui, &mut s.time_24h, "24-Hour Time", "Show 14:05 instead of 2:05 PM.");
            }
            2 => {
                let (mics, outs) = self.devices.get_or_insert_with(|| (
                    rodio::microphone::available_inputs().map(|l| l.iter().map(|d| d.to_string()).collect()).unwrap_or_default(),
                    rodio::speakers::available_outputs().map(|l| l.iter().map(|d| d.to_string()).collect()).unwrap_or_default(),
                ));
                ui.columns(2, |cols| {
                    let sides = [("INPUT DEVICE", "INPUT VOLUME", &mut s.mic, &*mics, &mut s.input_volume), ("OUTPUT DEVICE", "OUTPUT VOLUME", &mut s.speakers, &*outs, &mut s.output_volume)];
                    for (ui, (label, vol_label, current, list, volume)) in cols.iter_mut().zip(sides) {
                        field_label(ui, label);
                        let shown = if current.is_empty() { "Default".to_owned() } else { current.clone() };
                        egui::ComboBox::from_id_salt(label).width(ui.available_width() - 12.0).selected_text(shown).show_ui(ui, |ui| {
                            ui.selectable_value(current, String::new(), "Default");
                            for d in list { ui.selectable_value(current, d.clone(), d); }
                        });
                        ui.add_space(16.0);
                        field_label(ui, vol_label);
                        let mut p = *volume * 100.0;
                        ui.spacing_mut().slider_width = ui.available_width() - 80.0;
                        if ui.add(egui::Slider::new(&mut p, 0.0..=200.0).step_by(1.0).suffix("%")).changed() { *volume = p / 100.0; }
                    }
                });
                ui.add_space(8.0);
                if ui.link(RichText::new("Refresh device list").size(14.0)).clicked() { self.devices = None; }
                ui.label(RichText::new("Device changes apply to your next call; volumes change right away.").size(14.0).color(MUTED));
                ui.add_space(20.0);
                divider(ui);
                ui.add_space(20.0);
                field_label(ui, "INPUT SENSITIVITY");
                ui.spacing_mut().slider_width = (ui.available_width() - 70.0).min(500.0);
                ui.add(egui::Slider::new(&mut s.mic_gate, 0.0..=0.08).custom_formatter(|g, _| format!("{:.0}", g * 1000.0)));
                ui.label(RichText::new("How loud you need to be before others hear you. Raise it if background noise gets through.").size(14.0).color(MUTED));
                ui.add_space(20.0);
                divider(ui);
                ui.add_space(20.0);
                field_label(ui, "VOICE PROCESSING");
                ui.add_space(8.0);
                switch_row(ui, &mut s.echo_cancellation, "Echo Cancellation",
                    "Stops others hearing themselves when your speakers' sound gets into your mic. Changes right away, even mid-call.");
                #[cfg(windows)]
                switch_row(ui, &mut s.game_overlay, "Game Overlay",
                    "While you're in a call and a game fills the screen, shows who's in the call, who's talking, and who's muted, deafened, live or on camera. Works with borderless and windowed fullscreen, not exclusive fullscreen.");
                #[cfg(windows)]
                if s.game_overlay {
                    overlay_spot(ui, &mut s.overlay_pos);
                    ui.add_space(20.0);
                    divider(ui);
                    ui.add_space(20.0);
                }
                field_label(ui, "PEOPLE");
                ui.label(RichText::new(format!("{} with a custom volume, {} muted. Right-click someone in a call to change it.",
                    s.volumes.len(), s.muted_users.len())).size(14.0).color(MUTED));
                if (!s.volumes.is_empty() || !s.muted_users.is_empty()) && ui.button("Reset everyone to 100%").clicked() {
                    s.volumes.clear();
                    s.muted_users.clear();
                    if let Some(c) = &self.call { c.volumes.lock().unwrap().clear(); }
                }
            }
            3 => {
                switch_row(ui, &mut s.message_sounds, "Message Sounds", "A sound for DMs and messages that @mention you (not in chats you're looking at, or muted ones).");
                switch_row(ui, &mut s.flash, "Flash the Taskbar", "For DMs and messages that @mention you, while Dancord is in the background.");
                ui.add_space(12.0);
                field_label(ui, "KEYWORDS");
                ui.add(input(&mut s.keywords, f32::INFINITY).hint_text("dancord, my name, …"));
                ui.label(RichText::new("Messages with one of these words, separated by commas, notify you like an @mention (Equicord's KeywordNotify).").size(14.0).color(MUTED));
            }
            6 => switch_row(ui, &mut s.close_to_tray, "Close to the Tray",
                "Closing the window keeps Dancord running by the clock, so calls carry on and it still rings. Quit from the tray icon."),
            4 => {
                switch_row(ui, &mut s.silent_typing, "Hide That I'm Typing", "Others won't see \"… is typing\" for you (Vencord's SilentTyping).");
                switch_row(ui, &mut s.clear_urls, "Strip Tracking From Links", "ClearURLs: removes utm_*, fbclid, si and similar from links you send.");
            }
            _ => { // Plugins: Vencord's grid of cards
                ui.label(RichText::new("Vencord-style extras. All are off until you turn them on.").size(14.0).color(MUTED));
                ui.add_space(16.0);
                ui.columns(2, |cols| for (n, (_, field, name, text)) in plugins::PLUGINS.into_iter().enumerate() {
                    let ui = &mut cols[n % 2];
                    Frame::new().fill(RAIL).corner_radius(8).inner_margin(14).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(name).size(16.0).strong().color(TEXT));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let on = field(s);
                                if switch(ui, *on).clicked() { *on = !*on; }
                            });
                        });
                        ui.label(RichText::new(text).size(13.0).color(MUTED));
                    });
                    ui.add_space(8.0);
                });
            }
        }
        log_out
    }

    /// Ends everything tied to this login and goes back to the login screen.
    fn log_out(&mut self) {
        self.leave_call();
        forget_login();
        self.forget_status();
        log("Logged out");
        *self = App::new(self.ctx.clone()); // dropping the old App closes the gateway (its command channel goes away)
    }

    /// Plays a voice message, or stops it if it's the one playing. Only one plays at a time.
    fn toggle_voice(&mut self, url: String) {
        let same = self.playing.as_ref().is_some_and(|p| p.url == url && !p.done.load(Ordering::Relaxed));
        if let Some(p) = self.playing.take() { p.done.store(true, Ordering::Relaxed); }
        if !same { self.playing = Some(voice::play(url, self.tx.clone(), self.ctx.clone())); }
    }

    /// Starts a video in place, or pauses / resumes it if it's the one playing. Only one plays at a time.
    fn toggle_video(&mut self, src: String) {
        if let Some(v) = self.video.as_ref().filter(|v| v.url == src && !v.done.load(Ordering::Relaxed)) {
            v.paused.fetch_xor(true, Ordering::Relaxed);
            return;
        }
        if let Some(v) = self.video.take() { v.done.store(true, Ordering::Relaxed); }
        self.video = Some(video::play(src, self.video_volume, self.tx.clone(), self.ctx.clone()));
    }

    fn set_video_fullscreen(&mut self, on: bool) {
        if on {
            if self.video_fullscreen.is_none() {
                let was_fs = self.ctx.input(|i| i.viewport().fullscreen) == Some(true);
                self.video_fullscreen = Some(was_fs);
                if !was_fs { self.ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true)); }
            }
        } else if let Some(was_fs) = self.video_fullscreen.take() {
            if !was_fs { self.ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false)); }
        }
    }

    /// Fullscreen overlay for the active video: fills the screen keeping aspect ratio, with play/pause, volume, and exit.
    fn video_fullscreen_ui(&mut self) {
        if self.video_fullscreen.is_none() { return; }
        let Some(v) = self.video.as_ref().filter(|v| !v.done.load(Ordering::Relaxed)) else {
            self.set_video_fullscreen(false);
            return;
        };
        let ctx = self.ctx.clone();
        let screen = ctx.content_rect();
        self.blur_chat(); // F and Space are the player's here, not the hidden chat's
        let mut exit = ctx.input(|i| i.key_pressed(Key::Escape) || i.key_pressed(Key::F));
        if ctx.input(|i| i.key_pressed(Key::Space)) { v.paused.fetch_xor(true, Ordering::Relaxed); }
        let mut vol = (self.video_volume, self.video_prev_volume);
        egui::Area::new(egui::Id::unique("video-fullscreen")).fixed_pos(screen.min).order(egui::Order::Foreground).show(&ctx, |ui| {
            let (full, _) = ui.allocate_exact_size(screen.size(), Sense::hover());
            ui.painter().rect_filled(full, 0.0, Color32::BLACK);
            const BAR_H: f32 = 46.0;
            let bar_rect = Rect::from_min_max(egui::pos2(full.left(), full.bottom() - BAR_H), full.max);
            let view_rect = Rect::from_min_max(full.min, egui::pos2(full.right(), bar_rect.top()));
            if v.started.load(Ordering::Relaxed) {
                let draw = fit_in(v.tex.size_vec2(), view_rect);
                egui::Image::new(&v.tex).fit_to_exact_size(draw.size()).paint_at(ui, draw);
            } else {
                egui::Spinner::new().size(48.0).paint_at(ui, Rect::from_center_size(view_rect.center(), Vec2::splat(48.0)));
            }
            if v.paused.load(Ordering::Relaxed) && v.started.load(Ordering::Relaxed) {
                let (c, p) = (view_rect.center(), ui.painter());
                p.circle_filled(c, 34.0, Color32::from_black_alpha(170));
                p.add(egui::Shape::convex_polygon(vec![c + vec2(-10.0, -15.0), c + vec2(17.0, 0.0), c + vec2(-10.0, 15.0)], Color32::WHITE, Stroke::NONE));
            }
            let body = ui.interact(view_rect, egui::Id::unique("video-fs-body"), Sense::click());
            if body.double_clicked() { exit = true; }
            else if body.clicked() { v.paused.fetch_xor(true, Ordering::Relaxed); }
            let (toggle_fs, _) = video_controls_bar(ui, bar_rect, v, &mut vol, true);
            if toggle_fs { exit = true; }
        });
        (self.video_volume, self.video_prev_volume) = vol;
        if exit { self.set_video_fullscreen(false); }
    }

    /// Emoji and GIF picker, floating above the message box.
    /// The 📌 button: opens the open channel's pinned messages (fetched fresh each time, pins change), or closes them.
    fn toggle_pins(&mut self) {
        let Some(ch) = self.channel.clone() else { return };
        if self.pins.take().is_some_and(|(open, _)| open == ch) { return; } // was open here: now closed
        self.pins = Some((ch.clone(), None));
        discord::fetch_pins(self.token.clone().unwrap(), ch, self.tx.clone(), self.ctx.clone());
    }

    /// The pins popup, under the header on the right, as in Discord. Closes with Escape or on leaving the channel.
    fn pins_ui(&mut self) {
        if self.pins.as_ref().is_some_and(|(ch, _)| Some(ch) != self.channel.as_ref()) || self.ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.pins = None;
        }
        let Some((ch, list)) = &self.pins else { return };
        let (ctx, h24, mut jump) = (self.ctx.clone(), self.settings.time_24h, None);
        let close = side_popup(&ctx, "pins", "Pinned Messages", |ui| {
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| match list {
                None => { ui.label(RichText::new("Loading…").color(MUTED)); }
                Some(Err(e)) => { ui.label(RichText::new(format!("Couldn't load pinned messages: {e}")).color(DELETED)); }
                Some(Ok(l)) if l.is_empty() => { ui.label(RichText::new("This channel doesn't have any pinned messages yet.").color(MUTED)); }
                Some(Ok(l)) => for m in l { if message_card(ui, m, "", true, h24) { jump = Some((ch.clone(), m.id.clone())); } },
            });
        });
        if close || jump.is_some() { self.pins = None; }
        if let Some((ch, id)) = jump { self.jump_to(&ch, &id); }
    }

    /// The search popup, where the pins popup goes: the whole server, or just this DM.
    fn search_ui(&mut self) {
        let Some(mut s) = self.more.search.take() else { return };
        if Some(&s.channel) != self.channel.as_ref() || self.ctx.input(|i| i.key_pressed(Key::Escape)) { return; }
        let (ctx, h24) = (self.ctx.clone(), self.settings.time_24h);
        let (mut jump, mut page) = (None, None); // a result clicked; results to load, from this one on
        let close = side_popup(&ctx, "search", if s.guild.is_some() { "Search This Server" } else { "Search This Conversation" }, |ui| {
            let r = ui.add(input(&mut s.text, f32::INFINITY).id(egui::Id::unique("search-box")).hint_text("Search, or from:name  has:image"));
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) { page = Some(0); }
            if !std::mem::replace(&mut s.focused, true) { r.request_focus(); }
            ui.add_space(6.0);
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| match &s.found {
                _ if s.asked.is_empty() => { ui.label(RichText::new("Press Enter to search. from:name finds one person's messages; has: takes link, image, video, file, sound or sticker.").color(MUTED)); }
                None => { ui.label(RichText::new("Searching…").color(MUTED)); }
                Some(Err(e)) => { ui.label(RichText::new(format!("Couldn't search: {e}")).color(DELETED)); }
                Some(Ok((_, l))) if l.is_empty() => { ui.label(RichText::new("No results.").color(MUTED)); }
                Some(Ok((total, l))) => {
                    ui.label(RichText::new(format!("{} results", fmt_count(*total))).size(13.0).color(MUTED));
                    for m in l {
                        let place = if s.guild.is_some() { self.find_channel(&m.channel_id).unwrap_or_else(|| "In a thread".into()) } else { String::new() };
                        if message_card(ui, m, &place, self.can_open(&m.channel_id), h24) { jump = Some((m.channel_id.clone(), m.id.clone())); }
                    }
                    if (l.len() as u64) < *total && ui.add_enabled(s.loading.is_none(), egui::Button::new("More Results")).clicked() { page = Some(l.len()); }
                }
            });
        });
        if let Some(from) = page {
            if from == 0 {
                let names = &self.usernames;
                s.asked = discord::search_params(&s.text, |name| names.iter().find(|(_, u)| u.eq_ignore_ascii_case(name)).map(|(id, _)| id.clone()));
                s.found = None;
            }
            if !s.asked.is_empty() {
                self.more.asks += 1;
                s.loading = Some(self.more.asks);
                discord::search(self.token.clone().unwrap_or_default(), s.guild.as_deref(), &s.channel, &s.asked, from, self.more.asks, self.tx.clone(), ctx);
            }
        }
        if !close && jump.is_none() { self.more.search = Some(s); }
        if let Some((ch, id)) = jump { self.jump_to(&ch, &id); }
    }

    /// Channels and DMs matching what's typed in the quick switcher, best first: (id, name, server).
    fn switch_matches(&self, query: &str) -> Vec<(String, String, String)> {
        let q = query.trim().trim_start_matches(['#', '@']).to_lowercase();
        let mut found: Vec<_> = self.guilds.iter().flat_map(|g| g.channels.iter().map(move |c| (g, c))).filter(|(_, c)| !c.voice).filter_map(|(g, c)| {
            let name = c.name.trim_start_matches("# ").to_lowercase();
            let rank = if name.starts_with(&q) { 0 } else if name.contains(&q) { 1 } else if g.name.to_lowercase().contains(&q) { 2 } else { return None };
            Some(((rank, !self.mentions.contains_key(&c.id), !self.unread.contains(&c.id)), (g, c)))
        }).collect();
        found.sort_by_key(|(rank, _)| *rank); // stable: DMs first, newest conversation on top
        found.into_iter().take(10).map(|(_, (g, c))| (c.id.clone(), c.name.clone(), g.name.clone())).collect()
    }

    /// The quick switcher (Ctrl+K), or with a message to forward: where to?
    fn switcher_ui(&mut self) {
        let Some(mut s) = self.more.switcher.take() else { return };
        self.blur_chat();
        let ctx = self.ctx.clone();
        // before the text box sees them
        let (up, down, enter) = ctx.input_mut(|i| (i.consume_key(Modifiers::NONE, Key::ArrowUp), i.consume_key(Modifiers::NONE, Key::ArrowDown), i.consume_key(Modifiers::NONE, Key::Enter)));
        let mut go = None;
        let modal = dialog("switcher").frame(Frame::new().fill(MAIN).corner_radius(12).inner_margin(16)).show(&ctx, |ui| {
            ui.set_width(480.0_f32.min(ctx.content_rect().width() - 40.0));
            ui.label(RichText::new(if s.forward.is_some() { "Forward To" } else { "Where would you like to go?" }).size(16.0).strong().color(TEXT));
            ui.add_space(8.0);
            let r = ui.add(input(&mut s.text, f32::INFINITY).id(egui::Id::unique("switcher-box")).hint_text("Find a conversation or channel"));
            if r.changed() || s.list.is_none() { (s.pick, s.list) = (0, Some(self.switch_matches(&s.text))); }
            let list = s.list.as_deref().unwrap_or_default();
            let last = list.len().saturating_sub(1);
            s.pick = if up { s.pick.checked_sub(1).unwrap_or(last) } else if down && s.pick >= last { 0 } else { (s.pick + down as usize).min(last) };
            if enter { go = Some(s.pick); }
            r.request_focus();
            ui.add_space(8.0);
            ui.spacing_mut().item_spacing.y = 2.0;
            if list.is_empty() { ui.label(RichText::new("Nothing by that name.").color(MUTED)); }
            for (i, (id, name, server)) in list.iter().enumerate() {
                let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::click());
                if i == s.pick || r.hovered() { ui.painter().rect_filled(rect, 6.0, if i == s.pick { SELECTED } else { HOVER }); }
                ui.scope_builder(UiBuilder::new().max_rect(rect.shrink2(vec2(10.0, 0.0))).layout(egui::Layout::right_to_left(egui::Align::Center)), |ui| {
                    let small = |t: &str, c| egui::Label::new(RichText::new(t).size(12.0).color(c)).selectable(false); // unselectable: clicks reach the row
                    if let Some(n) = self.mentions.get(id) { ui.add(small(&n.to_string(), DELETED)); }
                    ui.add(small(server, MUTED));
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| rich_text(ui, name, 15.0, false, |t| RichText::new(t).size(15.0).color(TEXT)));
                });
                if r.clicked() { go = Some(i); }
            }
        });
        match go.and_then(|i| Some(s.list.as_ref()?.get(i)?.0.clone())) {
            Some(to) => match s.forward {
                Some((from, id)) => discord::forward(self.token.clone().unwrap_or_default(), from, id, &to, self.tx.clone(), ctx),
                None => { self.go_to_channel(&to); ctx.memory_mut(|m| m.request_focus(composer_id())); }
            },
            None => if !modal.should_close() { self.more.switcher = Some(s); },
        }
    }

    /// RelationshipNotifier's lines across the top, each until it's dismissed.
    fn notices_ui(&mut self, ui: &mut egui::Ui) {
        let text = self.more.notices.first();
        let mut done = false;
        let bar = Panel::top("notices").frame(Frame::new().fill(WARN.linear_multiply(0.25)).inner_margin(Margin::symmetric(16, 8)));
        slide_panel(ui, bar, text.is_some(), |ui| { ui.horizontal(|ui| {
            rich_text(ui, text.map_or("", |t| t), 15.0, false, |t| RichText::new(t).strong().color(TEXT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| done = ui.button("Dismiss").clicked());
        }); });
        if done { self.more.notices.remove(0); }
    }

    fn picker_ui(&mut self, channel: &str) {
        let Some(tab) = self.picker else { return };
        if self.ctx.input(|i| i.key_pressed(Key::Escape)) { self.picker = None; return; }
        let ctx = self.ctx.clone();
        egui::Window::new("picker").id(egui::Id::unique("picker")).fade_in(false).title_bar(false).resizable(false).collapsible(false)
            .anchor(Align2::RIGHT_BOTTOM, vec2(-24.0, -80.0)).fixed_size(vec2(372.0, 400.0))
            .frame(Frame::new().fill(SIDEBAR).corner_radius(10).inner_margin(10).shadow(Shadow { offset: [0, 4], blur: 20, spread: 0, color: Color32::from_black_alpha(140) }))
            .show(&ctx, |ui| {
                ui.horizontal(|ui| {
                    let back = ui.painter().add(egui::Shape::Noop);
                    for (t, name) in [(Picker::Emoji, "Emoji"), (Picker::Sticker, "Stickers"), (Picker::Gif, "GIFs")] {
                        let r = tab_button(ui, name, tab == t);
                        if tab == t { thumb(ui, back, "picker", Some(r.rect)); }
                        if r.clicked() { self.picker = Some(t); }
                    }
                });
                ui.separator();
                ui.multiply_opacity(appear(ui, "picker", tab as u8));
                match tab {
                    Picker::Emoji => { ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                        let mut pick = None;
                        // FakeNitro (and real Nitro) lists every server's emoji; normally only this server's
                        let here = self.guild;
                        let fake = self.settings.fake_nitro;
                        for (i, g) in self.guilds.iter().enumerate().filter(|(i, g)| (self.nitro || fake || *i == here) && !g.emojis.is_empty()) {
                            field_label(ui, &g.name.to_uppercase());
                            ui.horizontal_wrapped(|ui| for e in &g.emojis {
                                // without Nitro: other servers' emoji and animated ones only work via FakeNitro
                                let usable = self.nitro || (i == here && !e.animated);
                                if !usable && !fake { continue; }
                                let b = egui::Button::image(egui::Image::new(e.url.as_str()).fit_to_exact_size(Vec2::splat(28.0))).frame(false);
                                if ui.add(b).on_hover_text(format!(":{}:", e.name)).clicked() {
                                    pick = Some(e.code.clone());
                                }
                            });
                            ui.add_space(6.0);
                        }
                        field_label(ui, "EMOJI");
                        ui.horizontal_wrapped(|ui| for e in EMOJI.split_whitespace() {
                            let Some(png) = discord::twemoji(e) else { continue };
                            if ui.add(egui::Button::image(twemoji_image(e, png).fit_to_exact_size(Vec2::splat(28.0))).frame(false)).on_hover_text(e).clicked() { pick = Some(e.to_owned()); }
                        });
                        if let Some(code) = pick {
                            let (text, id) = match self.editing.get_mut(channel).filter(|_| self.picker_edit) {
                                Some(e) => (&mut e.text, edit_id(&e.msg)),
                                None => (&mut self.input, composer_id()),
                            };
                            let at = text.len();
                            complete_emoji(text, &mut self.suggest_pick, ui.ctx(), id, at, &code);
                        }
                    }); }
                    Picker::Sticker => {
                        let (here, fake) = (self.guild, self.settings.fake_nitro);
                        let mut send: Option<(bool, String)> = None;
                        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                            let mut any = false;
                            for (i, g) in self.guilds.iter().enumerate().filter(|(i, g)| (self.nitro || fake || *i == here) && !g.stickers.is_empty()) {
                                any = true;
                                field_label(ui, &g.name.to_uppercase());
                                ui.horizontal_wrapped(|ui| for st in &g.stickers {
                                    let usable = self.nitro || i == here;
                                    let b = egui::Button::image(egui::Image::new(st.url.as_str()).fit_to_exact_size(Vec2::splat(64.0))).frame(false);
                                    if ui.add(b).on_hover_text(&st.name).clicked() {
                                        send = Some((usable, if usable { st.id.clone() } else { st.link.clone() }));
                                    }
                                });
                                ui.add_space(6.0);
                            }
                            if !any {
                                let hint = if !self.nitro && !fake { "No stickers here. Enable FakeNitro in Settings → Plugins to use stickers from all servers." } else { "No stickers in your servers." };
                                ui.label(RichText::new(hint).color(MUTED));
                            }
                        });
                        if let Some((native, payload)) = send {
                            let (token, reply, tx, ctx) = (self.token.clone().unwrap(), self.take_reply(), self.tx.clone(), self.ctx.clone());
                            if native { discord::send_sticker(token, channel.to_owned(), payload, reply, tx, ctx); }
                            else { discord::send_message(token, channel.to_owned(), payload, reply, tx, ctx); }
                            self.picker = None;
                            if self.more.old_view.contains(channel) { self.open_channel(channel.to_owned()); } // to see it
                        }
                    }
                    Picker::Gif => {
                        let r = ui.add(TextEdit::singleline(&mut self.gif_query).hint_text("Search GIFs").desired_width(f32::INFINITY).margin(vec2(8.0, 6.0)));
                        if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) && !self.gif_query.trim().is_empty() {
                            discord::search_gifs(self.token.clone().unwrap(), self.gif_query.trim().to_owned(), self.tx.clone(), self.ctx.clone());
                        }
                        let mut send = None;
                        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                            if self.gifs.is_empty() { ui.label(RichText::new("Type and press Enter to search.").color(MUTED)); }
                            ui.horizontal_wrapped(|ui| for g in &self.gifs {
                                let size = vec2(170.0, (170.0 * g.h / g.w.max(1.0)).clamp(60.0, 240.0));
                                let img = egui::Image::new(g.preview.as_str()).fit_to_exact_size(size).corner_radius(6).sense(Sense::click());
                                if ui.add(img).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() { send = Some(g.url.clone()); }
                            });
                        });
                        if let Some(url) = send {
                            let reply = self.take_reply();
                            discord::send_message(self.token.clone().unwrap(), channel.to_owned(), url, reply, self.tx.clone(), self.ctx.clone());
                            self.picker = None;
                            if self.more.old_view.contains(channel) { self.open_channel(channel.to_owned()); } // to see it
                        }
                    }
                }
            });
    }
}

// Discord's dark theme, sampled from its client (2026)
const RAIL: Color32 = Color32::from_rgb(0x2c, 0x2d, 0x32); // the frame: server rail and channel list share it
const SIDEBAR: Color32 = RAIL;
const MAIN: Color32 = Color32::from_rgb(0x32, 0x33, 0x39); // chat
const INPUT: Color32 = Color32::from_rgb(0x39, 0x3a, 0x41); // message box, embeds, file cards
const CARD_EDGE: Color32 = Color32::from_rgb(0x3d, 0x3e, 0x44); // outline of those
const HOVER: Color32 = Color32::from_rgb(0x36, 0x37, 0x3d);
const SELECTED: Color32 = Color32::from_rgb(0x41, 0x42, 0x48);
const BORDER: Color32 = Color32::from_rgb(0x39, 0x3a, 0x3f); // rail edge
const LINE: Color32 = Color32::from_rgb(0x3e, 0x3f, 0x45); // under the headers, date dividers
const PANEL: Color32 = Color32::from_rgb(0x36, 0x37, 0x3e); // the floating user panel
const MSG_HOVER: Color32 = Color32::from_rgb(0x2e, 0x2f, 0x35);
const ACCENT: Color32 = Color32::from_rgb(0x58, 0x65, 0xf2); // blurple
const TEXT: Color32 = Color32::from_rgb(0xf2, 0xf3, 0xf5);
const MUTED: Color32 = Color32::from_rgb(0xa2, 0xa3, 0xaa);
const CHANNEL: Color32 = Color32::from_rgb(0xab, 0xac, 0xb2); // unselected channel / DM names
const LINK: Color32 = Color32::from_rgb(0x76, 0xaf, 0xf6);
const ONLINE: Color32 = Color32::from_rgb(0x43, 0xa2, 0x5a);
const WARN: Color32 = Color32::from_rgb(0xf0, 0xb2, 0x32);
const DELETED: Color32 = Color32::from_rgb(0xf2, 0x3f, 0x43); // MessageLogger, hang up, "NEW"

fn apply_theme(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    (v.panel_fill, v.window_fill, v.extreme_bg_color, v.faint_bg_color) = (MAIN, MAIN, INPUT, HOVER);
    v.hyperlink_color = LINK;
    v.selection.bg_fill = ACCENT.linear_multiply(0.6);
    v.override_text_color = Some(TEXT);
    v.window_stroke = Stroke::new(1.0, BORDER);
    v.window_corner_radius = CornerRadius::same(8);
    v.interact_cursor = Some(egui::CursorIcon::PointingHand); // hand over everything clickable
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE); // separators
    let button = Color32::from_rgb(0x4e, 0x50, 0x58); // Discord's grey buttons
    for (w, fill) in [(&mut v.widgets.inactive, button), (&mut v.widgets.hovered, button.gamma_multiply(1.15)), (&mut v.widgets.active, button.gamma_multiply(1.3))] {
        (w.bg_fill, w.weak_bg_fill, w.bg_stroke, w.corner_radius) = (fill, fill, Stroke::NONE, CornerRadius::same(8));
    }
    ctx.set_visuals(v);
    ctx.global_style_mut(|s| {
        s.spacing.item_spacing = vec2(8.0, 6.0);
        s.spacing.button_padding = vec2(14.0, 7.0);
        s.text_styles.insert(TextStyle::Body, FontId::proportional(16.0));
        s.text_styles.insert(TextStyle::Button, FontId::proportional(14.0));
        s.text_styles.insert(TextStyle::Small, FontId::proportional(12.0));
        // every animation here takes its length from this
        if motion_off() { (s.animation_time, s.scroll_animation) = (0.0, egui::style::ScrollAnimation::none()); }
    });
}

/// Windows' "Animation effects" accessibility setting is off.
#[cfg(windows)]
fn motion_off() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW};
    let mut on = windows::core::BOOL(1);
    unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some((&raw mut on).cast()), Default::default()).is_ok() && !on.as_bool() }
}
#[cfg(not(windows))]
fn motion_off() -> bool { false }

/// 0 → 1, fast then slow, over the moment after `since`.
fn progress(ctx: &egui::Context, since: f64) -> f32 {
    let t = ctx.input(|i| (i.time - since) as f32 + i.predicted_dt * 0.5) / ctx.global_style().animation_time.max(0.001);
    if t < 1.0 { ctx.request_repaint(); }
    egui::emath::easing::cubic_out(t.min(1.0))
}

/// 0 → 1 over the moment after `key` changes: the opacity of what was just switched to.
fn appear(ui: &egui::Ui, place: &str, key: impl std::hash::Hash + std::fmt::Debug) -> f32 {
    let (id, key, now) = (egui::Id::unique(("appear", place)), egui::Id::unique(key), ui.input(|i| i.time));
    let since = ui.data_mut(|d| {
        let last = d.get_temp_mut_or(id, (key, f64::NEG_INFINITY));
        if last.0 != key { *last = (key, now); }
        last.1
    });
    progress(ui.ctx(), since)
}

/// How a spring moves, as on iOS: how long one swing takes (seconds), and its damping: at 1 it settles without overshooting.
type Feel = (f32, f32);
const SMOOTH: Feel = (0.32, 1.0);
const SNAPPY: Feel = (0.3, 0.8);
const BOUNCY: Feel = (0.35, 0.6); // only for small things that just came: badges, reactions

#[derive(Clone, Copy)]
struct Spring { x: f32, v: f32, time: f64, pass: u64 }

/// Where a spring pulled to `to` is after `dt` seconds, and how fast it moves then (exact, so any frame rate gives the same).
fn spring_step((x, v): (f32, f32), to: f32, (swing, damping): Feel, dt: f32) -> (f32, f32) {
    let (w, d) = (std::f32::consts::TAU / swing, x - to);
    let fade = (-damping.min(1.0) * w * dt).exp();
    if damping >= 1.0 {
        let b = v + w * d;
        return (to + (d + b * dt) * fade, (b - w * (d + b * dt)) * fade);
    }
    let wd = w * (1.0 - damping * damping).sqrt();
    let b = (v + damping * w * d) / wd;
    let (sin, cos) = (wd * dt).sin_cos();
    (to + fade * (d * cos + b * sin), fade * ((b * wd - damping * w * d) * cos - (d * wd + damping * w * b) * sin))
}

/// Something that moves to `to`. Interrupted, it turns round from where it is at the speed it has, which easing curves can't.
/// Not drawn in the last pass (new, or scrolled back into view): already there.
fn spring(ctx: &egui::Context, id: egui::Id, to: f32, feel: Feel) -> f32 { spring_from(ctx, id, to, to, feel) }

/// The same, but what wasn't drawn in the last pass starts at `from`.
fn spring_from(ctx: &egui::Context, id: egui::Id, from: f32, to: f32, feel: Feel) -> f32 {
    let (time, dt) = ctx.input(|i| (i.time, i.stable_dt.min(0.05)));
    let (pass, off) = (ctx.cumulative_pass_nr(), ctx.global_style().animation_time == 0.0);
    let s = ctx.data_mut(|d| {
        let s = d.get_temp_mut_or(id, Spring { x: from, v: 0.0, time: f64::NEG_INFINITY, pass });
        if pass > s.pass + 1 { (s.x, s.v) = (from, 0.0); }
        (s.x, s.v) = if off { (to, 0.0) } else { spring_step((s.x, s.v), to, feel, dt.min((time - s.time) as f32)) }; // asked again in the same pass: no time went by
        if (s.x - to).abs() < 0.001 && s.v.abs() < 0.02 { (s.x, s.v) = (to, 0.0); }
        (s.time, s.pass) = (time, pass);
        *s
    });
    if s.x != to || s.v != 0.0 { ctx.request_repaint(); }
    s.x
}

/// Whether this was drawn in the last pass too: then what's new in it just came, rather than scrolled into view with it.
fn drawn_before(ctx: &egui::Context, id: egui::Id) -> bool {
    let pass = ctx.cumulative_pass_nr();
    ctx.data_mut(|d| std::mem::replace(d.get_temp_mut_or(id, 0), pass) + 1 >= pass)
}

/// How lit up something is, 0 to 1, following `on` quickly. Rows of a scrolled list need an `id` of their own:
/// egui's automatic ones move to another row as it scrolls.
fn glow(ui: &egui::Ui, id: egui::Id, on: bool) -> f32 { spring(ui.ctx(), id.with("glow"), f32::from(on), (0.2, 1.0)) }

/// A list row's background over `base`, and how lit up its text is.
fn row_glow(ui: &egui::Ui, id: egui::Id, base: Color32, selected: bool, hovered: bool) -> (Color32, f32) {
    let (hot, sel) = (glow(ui, id.with("hot"), hovered), glow(ui, id.with("selected"), selected));
    (base.lerp_to_gamma(HOVER, hot).lerp_to_gamma(SELECTED, sel), hot.max(sel))
}

/// Moves or scales what `ui`'s layer painted since `from` (only the picture: clicks stay where they were).
fn shift(ui: &egui::Ui, from: egui::layers::ShapeIdx, by: egui::emath::TSTransform) {
    if by == egui::emath::TSTransform::IDENTITY { return; }
    let to = ui.painter().add(egui::Shape::Noop);
    ui.ctx().graphics_mut(|g| g.entry(ui.layer_id()).transform_after_rounding_range(from, to, by));
}

/// `k` times as big, seen from `p`.
fn scaled(p: egui::Pos2, k: f32) -> egui::emath::TSTransform { egui::emath::TSTransform::new(p.to_vec2() * (1.0 - k), k) }

/// Draws `body`, remembering the picture; once not `show`n, draws that: what a closing bar last said, while it goes.
fn or_last(ui: &mut egui::Ui, id: egui::Id, show: bool, body: impl FnOnce(&mut egui::Ui)) {
    type Last = (egui::Pos2, f32, Arc<Vec<egui::epaint::ClippedShape>>);
    let (id, at) = (id.with("last"), ui.max_rect().min);
    if show {
        let from = ui.painter().add(egui::Shape::Noop);
        body(ui);
        let shapes = ui.ctx().graphics(|g| g.get(ui.layer_id()).map_or(Vec::new(), |l| l.all_entries().skip(from.0).cloned().collect()));
        ui.data_mut(|d| d.insert_temp::<Last>(id, (at, ui.min_rect().height(), Arc::new(shapes))));
    } else if let Some((was, height, shapes)) = ui.data(|d| d.get_temp::<Last>(id)) {
        ui.set_min_height(height);
        for s in shapes.iter() {
            let mut shape = s.shape.clone();
            shape.translate(at - was);
            ui.painter().with_clip_rect(ui.clip_rect().intersect(s.clip_rect.translate(at - was))).add(shape);
        }
    }
}

/// A bar or card at an edge that slides in and out.
fn slide_panel(ui: &mut egui::Ui, panel: Panel, show: bool, body: impl FnOnce(&mut egui::Ui)) {
    panel.show_collapsible(ui, &mut { show }, |ui| or_last(ui, ui.scope_id(), show, body));
}

/// A line or two that open up between others and fold away again, moving those along. `id`: what it is, and in which channel.
fn reveal(ui: &mut egui::Ui, id: (&str, &str), show: bool, body: impl FnOnce(&mut egui::Ui)) {
    let id = egui::Id::unique(("reveal", id));
    let t = spring(ui.ctx(), id, f32::from(show), SMOOTH);
    if t <= 0.0 && !show { ui.skip_ahead_auto_ids(2); return; } // what follows keeps its ids: a press on it mustn't get lost
    // (its height, how see-through and how tall it was drawn last)
    let (height, faded, tall) = ui.data(|d| d.get_temp::<(f32, f32, f32)>(id)).unwrap_or((0.0, 1.0, 0.0));
    let room = ui.available_rect_before_wrap();
    let mut inner = ui.new_child(UiBuilder::new().max_rect(room));
    if t < 1.0 {
        inner.set_clip_rect(ui.clip_rect().intersect(Rect::from_min_size(room.min, vec2(room.width(), height * t))));
        inner.multiply_opacity(if show { t } else { t / faded }); // closing, it's the picture from then: as faded as that was
    }
    or_last(&mut inner, id, show, body);
    let size = inner.min_rect().size();
    ui.data_mut(|d| d.insert_temp(id, (size.y, if show { t } else { faded }, size.y * t)));
    if size.y * t != tall { ui.ctx().request_discard("reveal"); } // the panel round it is as tall as in the last pass: lay it out again
    ui.allocate_space(vec2(size.x, size.y * t));
}

/// The highlight behind the chosen one of some tabs: it slides over from the one before. `back`: a shape kept behind them all.
fn thumb(ui: &egui::Ui, back: egui::layers::ShapeIdx, place: &str, chosen: Option<Rect>) {
    let Some(r) = chosen else { return };
    let at = ui.min_rect().min; // where they start, so it doesn't slide when they all move (scrolling, a resized window)
    let side = |name: &str, to: f32| spring(ui.ctx(), egui::Id::unique(("thumb", place, name)), to, SMOOTH);
    let (min, max) = (vec2(side("l", r.left() - at.x), side("t", r.top() - at.y)), vec2(side("r", r.right() - at.x), side("b", r.bottom() - at.y)));
    ui.painter().set(back, egui::Shape::rect_filled(Rect::from_min_max(at + min, at + max), 4.0, SELECTED));
}

/// One of a row of tabs; `thumb` draws what's behind the chosen one.
fn tab_button(ui: &mut egui::Ui, name: &str, on: bool) -> egui::Response {
    ui.add(egui::Button::new(RichText::new(name).size(15.0).color(if on { TEXT } else { CHANNEL })).fill(Color32::TRANSPARENT).corner_radius(4).min_size(vec2(0.0, 28.0)))
}

/// How far a picture has faded in since it arrived; 0: it isn't here yet. One loaded before is simply there.
fn faded(ui: &egui::Ui, pic: &egui::Image, url: &str, size: Vec2) -> f32 {
    let ready = !url.is_empty() && matches!(pic.load_for_size(ui.ctx(), size), Ok(egui::load::TexturePoll::Ready { .. }));
    let t = spring(ui.ctx(), egui::Id::unique(("picture", url)), f32::from(ready), SMOOTH);
    if ready { t } else { 0.0 }
}

/// A button held down sinks in, and springs back when let go. Long rows and big pictures don't: they light up, if anything.
fn press_motion(ctx: &egui::Context, pressed: &mut Option<egui::Id>) {
    let own = ctx.data(|d| d.get_temp::<egui::Id>(egui::Id::unique("own-press"))); // the switch being held: it stretches instead
    let under = ctx.viewport(|vp| vp.interact_widgets.hovered.iter().copied().find(|id| Some(*id) != own && vp.this_pass.widgets.get(*id).is_some_and(|w|
        w.sense.senses_click() && !w.sense.senses_drag() && w.rect.height() <= 120.0 && w.rect.width() <= w.rect.height() * 5.0 && w.id != w.layer_id.id.with("move"))));
    let held = under.filter(|id| ctx.read_response(*id).is_some_and(|r| r.enabled() && r.is_pointer_button_down_on()));
    if held.is_some() { *pressed = held; }
    let Some(id) = *pressed else { return };
    let t = spring_from(ctx, id.with("press"), 0.0, f32::from(held.is_some()), if held.is_some() { (0.15, 1.0) } else { (0.3, 0.6) });
    let Some(w) = ctx.viewport(|vp| vp.this_pass.widgets.get(id).copied()).filter(|_| t != 0.0 || held.is_some()) else { *pressed = None; return };
    let by = scaled(w.rect.center(), 1.0 - t * (4.0 / w.rect.width().max(w.rect.height()).max(1.0)).min(0.12));
    ctx.graphics_mut(|g| {
        let list = g.entry(w.layer_id);
        for i in 0..list.next_idx().0 {
            list.mutate_shape(egui::layers::ShapeIdx(i), |s| if w.rect.expand(8.0).contains_rect(s.shape.visual_bounding_rect()) { s.transform_after_tessellation = by * s.transform_after_tessellation; });
        }
    });
}

/// One of the phone layout's screens, and what it last drew.
type Screen = (Pane, Vec<egui::epaint::ClippedShape>);

/// The phone layout's screens, pushed and popped as on iOS: the deeper one lies on top and comes in from the right (or leaves
/// there), while the one under it moves a third as far and darkens. `from`: where `pane`'s picture starts in `ui`'s layer.
fn screen_motion(ui: &egui::Ui, pane: Pane, from: egui::layers::ShapeIdx, area: Rect, shown: &mut Option<Screen>, left: &mut Option<Screen>) {
    let (ctx, layer) = (ui.ctx(), ui.layer_id());
    let me = egui::LayerId::new(egui::Order::Middle, egui::Id::unique("me-panel")); // floats over the list: goes with it
    let now: Vec<_> = ctx.graphics(|g| g.get(layer).into_iter().flat_map(|l| l.all_entries().skip(from.0)).chain(g.get(me).into_iter().flat_map(|l| l.all_entries())).cloned().collect());
    let id = egui::Id::unique("pane");
    let mut at = spring(ctx, id, pane as u8 as f32, (0.34, 1.0));
    if let Some(last) = shown.take() && last.0 != pane {
        let a = last.0 as u8 as f32;
        if (at - a) * (pane as u8 as f32 - a) < 0.0 { // on again before it got to `last`: start from there
            at = a;
            ctx.data_mut(|d| if let Some(mut s) = d.get_temp::<Spring>(id) { s.x = a; d.insert_temp(id, s); });
        }
        *left = Some(last);
    }
    if at == pane as u8 as f32 { *left = None; }
    if let Some((old, picture)) = left {
        let (a, b) = (*old as u8 as f32, pane as u8 as f32);
        let t = ((at - a) / (b - a)).clamp(0.0, 1.0);
        let moved = |shapes: &[egui::epaint::ClippedShape], x: f32| shapes.iter().cloned().map(|mut s| {
            s.clip_rect = s.clip_rect.translate(vec2(x, 0.0));
            s.transform_after_tessellation = egui::emath::TSTransform::from_translation(vec2(x, 0.0)) * s.transform_after_tessellation;
            s
        }).collect::<Vec<_>>();
        let (under, top, out) = if b > a { (&*picture, &now, 1.0 - t) } else { (&now, &*picture, t) }; // out: how far away the top one is
        let mut all = moved(under, (out - 1.0) * area.width() / 3.0);
        all.push(egui::epaint::ClippedShape::new(area, egui::Shape::rect_filled(area, 0.0, Color32::from_black_alpha(((1.0 - out) * 60.0) as u8))));
        all.extend(moved(top, out * area.width()));
        ctx.graphics_mut(|g| {
            *g.entry(me) = Default::default();
            let list = g.entry(layer);
            while list.next_idx().0 < from.0 + all.len() { list.add(area, egui::Shape::Noop); }
            for (i, shape) in all.into_iter().enumerate() { list.mutate_shape(egui::layers::ShapeIdx(from.0 + i), |s| *s = shape); }
        });
    }
    *shown = Some((pane, now));
}

/// The member list on the right (the whole screen on a phone).
fn member_panel(ui: &mut egui::Ui, id: &'static str, mobile: bool, open: bool, body: impl FnOnce(&mut egui::Ui)) {
    let t = if mobile { f32::from(open) } else { spring(ui.ctx(), egui::Id::unique((id, "slide")), f32::from(open), SMOOTH) };
    if t <= 0.0 && !open { return; }
    let width = if mobile { ui.available_width() } else { 240.0 };
    // it takes its room at once and only looks like it slides: narrowing the chat bit by bit would rewrap every message each frame
    ui.painter().rect_filled(ui.available_rect_before_wrap(), 0.0, MAIN);
    let from = ui.painter().add(egui::Shape::Noop);
    Panel::right(id).resizable(false).exact_size(width).frame(Frame::new().fill(SIDEBAR).inner_margin(Margin::symmetric(8, 16))).show(ui, body);
    shift(ui, from, egui::emath::TSTransform::from_translation(vec2((1.0 - t) * width, 0.0)));
}

/// Three dots taking turns to hop, from `left` on (16 px wide): someone's typing.
fn typing_dots(ui: &egui::Ui, left: egui::Pos2, color: Color32) {
    let moving = ui.style().animation_time > 0.0 && ui.input(|i| i.focused);
    if moving { ui.ctx().request_repaint_after(Duration::from_millis(33)); }
    let time = ui.input(|i| i.time);
    for i in 0..3 {
        let turn = (time * 1.1 - i as f64 * 0.15).fract() as f32;
        let up = if moving { (turn * std::f32::consts::TAU).sin().max(0.0) * 3.0 } else { 0.0 };
        ui.painter().circle_filled(left + vec2(2.0 + i as f32 * 6.0, -up), 1.8, color);
    }
}

/// The green ring round someone talking, fading in and out.
fn talk_ring(ui: &egui::Ui, id: &str, c: egui::Pos2, radius: f32, since: Option<&std::time::Instant>) {
    let t = glow(ui, egui::Id::unique(("talk", id, radius as u32)), since.is_some_and(|t| t.elapsed() < Duration::from_millis(300)));
    if t > 0.0 { ui.painter().circle_stroke(c, radius, Stroke::new(2.0, ONLINE.gamma_multiply(t))); }
}

/// The popups that grow into place and go again: name, layer, whether it's a dialog (what it paints first, the dimmed window
/// behind it, only fades), and the size it starts at. Below 1 it grows out of where it was opened and goes back there; above
/// 1 it settles onto the window and only fades when it goes, as an iOS alert. Give a new one `.fade_in(false)` or `dialog`.
const OVERLAYS: [(&str, egui::Order, bool, f32); 16] = {
    use egui::Order::{Foreground, Middle};
    [
        ("msg-menu", Foreground, false, 0.6), ("ctx-menu", Foreground, false, 0.6), ("suggest", Foreground, false, 1.0),
        ("picker", Middle, false, 0.7), ("pins", Middle, false, 0.7), ("search", Middle, false, 0.7), ("go-live", Middle, false, 0.8),
        ("settings", Foreground, true, 1.06), ("too-big", Foreground, true, 1.12), ("delete-message", Foreground, true, 1.12),
        ("join-server", Foreground, true, 1.12), ("invite-people", Foreground, true, 1.12), ("server-settings", Foreground, true, 1.12),
        ("switcher", Foreground, true, 1.12), ("profile", Foreground, true, 0.6), ("viewer", Foreground, true, 0.5),
    ]
};

/// One of the dialogs in `OVERLAYS`.
fn dialog(name: &str) -> egui::Modal {
    let id = egui::Id::unique(name);
    egui::Modal::new(id).area(egui::Modal::default_area(id).fade_in(false))
}

/// Moves and fades the `OVERLAYS` as they open, and draws what each last showed while it goes. Only the picture: to the app
/// and to clicks they open and close at once. Call it when they've all been drawn.
fn overlay_motion(ctx: &egui::Context, ghosts: &mut HashMap<&'static str, Ghost>) {
    for (name, order, dialog, start) in OVERLAYS {
        let id = egui::Id::unique(name);
        let layer = egui::LayerId::new(order, id);
        let shown = ctx.graphics(|g| g.get(layer).filter(|l| !l.is_empty()).cloned());
        let open = shown.is_some();
        if let Some(shapes) = shown {
            let from = ghosts.get(name).filter(|g| g.open).map_or_else(|| ctx.input(|i| i.pointer.interact_pos()), |g| g.from);
            ghosts.insert(name, Ghost { shapes, from, open });
        }
        let Some(g) = ghosts.get_mut(name) else { continue };
        g.open = open;
        let feel = if !open { (0.25, 1.0) } else if start > 1.0 { (0.3, 1.0) } else { (0.34, 0.82) };
        let t = spring_from(ctx, id.with("grown"), 0.0, f32::from(open), feel);
        let seen = (if start < 1.0 { t * 1.6 } else { t }).clamp(0.0, 1.0); // one that grows is there well before it's done
        if !open && seen < 0.004 { ghosts.remove(name); continue; }
        if open && t == 1.0 { continue; }
        let k = if start >= 1.0 && !open { 1.0 } else { egui::lerp(start..=1.0, t) };
        let rect = egui::AreaState::load(ctx, id).unwrap_or_default().rect();
        let from = match g.from { Some(p) if start < 1.0 => if dialog { p } else { rect.clamp(p) }, _ => rect.center() };
        let mut shapes = g.shapes.clone();
        for i in 0..shapes.next_idx().0 {
            shapes.mutate_shape(egui::layers::ShapeIdx(i), |s| {
                egui::epaint::shape_transform::adjust_colors(&mut s.shape, move |c| *c = c.gamma_multiply(seen));
                if dialog && i == 0 { return; }
                s.clip_rect = scaled(from, k).mul_rect(s.clip_rect);
                s.transform_after_tessellation = scaled(from, k) * s.transform_after_tessellation;
            });
        }
        ctx.graphics_mut(|g| *g.entry(layer) = shapes);
    }
}

/// Inter for the interface (open licence, a clean UI face close to Discord's), then bundled Noto fonts so every
/// script, symbol and emoji still renders (egui's built-in font is Latin-only). Files and licences: assets/fonts.
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let bundled: [(&str, &'static [u8]); 6] = [
        ("Inter", include_bytes!("../assets/fonts/Inter.ttf")),
        ("NotoSans", include_bytes!("../assets/fonts/NotoSans.ttf")), // everything Inter doesn't cover (Greek, Cyrillic extras, …)
        ("NotoSansSC", include_bytes!("../assets/fonts/NotoSansSC.ttf")), // Chinese + Japanese
        ("NotoSansMath", include_bytes!("../assets/fonts/NotoSansMath.ttf")), // the 𝓯𝓪𝓷𝓬𝔂 letters people put in names
        ("NotoSansSymbols2", include_bytes!("../assets/fonts/NotoSansSymbols2.ttf")),
        ("NotoEmoji", include_bytes!("../assets/fonts/NotoEmoji.ttf")),
    ];
    for (i, (name, bytes)) in bundled.into_iter().enumerate() {
        fonts.font_data.insert(name.into(), Arc::new(egui::FontData::from_static(bytes)));
        let family = fonts.families.entry(egui::FontFamily::Proportional).or_default();
        if i < 2 { family.insert(i, name.into()) } else { family.push(name.into()) } // Inter, then Noto Sans, then the rest
        if i > 1 { fonts.families.entry(egui::FontFamily::Monospace).or_default().push(name.into()); }
    }
    ctx.set_fonts(fonts);
}

fn field_label(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(12.0).strong().color(MUTED));
}

/// The Friends entry at the top of the DM list: a person icon, and the incoming requests' red count. True when clicked.
fn friends_row(ui: &mut egui::Ui, selected: bool, pending: usize) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 42.0), Sense::click());
    let (fill, lit) = row_glow(ui, resp.id, SIDEBAR, selected, resp.hovered());
    ui.painter().rect_filled(rect, 4.0, fill);
    let color = CHANNEL.lerp_to_gamma(TEXT, lit);
    let c = rect.left_center() + vec2(26.0, 0.0);
    ui.painter().circle_filled(c + vec2(0.0, -4.0), 4.5, color); // head
    ui.painter().rect_filled(Rect::from_center_size(c + vec2(0.0, 6.0), vec2(14.0, 7.0)), CornerRadius { nw: 6, ne: 6, sw: 1, se: 1 }, color); // shoulders
    ui.painter().text(rect.left_center() + vec2(52.0, 0.0), Align2::LEFT_CENTER, "Friends", FontId::proportional(16.0), color);
    mention_badge(ui, egui::Id::unique("pending"), rect.right_center() - vec2(18.0, 0.0), pending as u32, fill);
    resp.clicked()
}

/// A round action button as on the Friends page; `glyph` "message" is a drawn speech bubble. True when clicked.
fn round_button(ui: &mut egui::Ui, glyph: &str, hot_color: Color32, tip: &str) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(36.0), Sense::click());
    let hot = glow(ui, resp.id, resp.hovered());
    let p = ui.painter();
    p.circle_filled(rect.center(), 18.0, RAIL.lerp_to_gamma(SELECTED, hot));
    let color = MUTED.lerp_to_gamma(hot_color, hot);
    if glyph == "message" {
        let c = rect.center();
        p.rect_filled(Rect::from_center_size(c + vec2(0.0, -1.0), vec2(16.0, 12.0)), 4.0, color);
        p.add(egui::Shape::convex_polygon(vec![c + vec2(-5.0, 4.0), c + vec2(-1.0, 4.0), c + vec2(-6.0, 9.0)], color, Stroke::NONE));
    } else {
        p.text(rect.center(), Align2::CENTER_CENTER, glyph, FontId::proportional(16.0), color);
    }
    resp.on_hover_text(tip).clicked()
}

/// A thin full-width line between settings sections.
fn divider(ui: &mut egui::Ui) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().hline(r.x_range(), r.center().y, Stroke::new(1.0, LINE));
}

/// Discord's on/off switch: green with the knob right when on, grey with it left when off.
fn switch(ui: &mut egui::Ui, on: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(40.0, 24.0), Sense::click());
    let held = resp.is_pointer_button_down_on();
    if held { ui.data_mut(|d| d.insert_temp(egui::Id::unique("own-press"), resp.id)); }
    let t = spring(ui.ctx(), resp.id, f32::from(on), SNAPPY).clamp(0.0, 1.0);
    let wide = 9.0 + 2.5 * spring(ui.ctx(), resp.id.with("held"), f32::from(held), (0.2, 1.0)); // the knob stretches under a finger
    let off = Color32::from_rgb(0x72, 0x76, 0x7d);
    ui.painter().rect_filled(rect, 12.0, off.lerp_to_gamma(Color32::from_rgb(0x23, 0xa5, 0x5a), t));
    let x = egui::lerp(rect.left() + 3.0 + wide..=rect.right() - 3.0 - wide, t);
    ui.painter().rect_filled(Rect::from_center_size(egui::pos2(x, rect.center().y), vec2(wide * 2.0, 18.0)), 9.0, Color32::WHITE);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A setting with its switch on the right and what it does underneath, then a divider.
fn switch_row(ui: &mut egui::Ui, on: &mut bool, title: &str, about: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(title).size(16.0).color(TEXT));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| if switch(ui, *on).clicked() { *on = !*on; });
    });
    ui.label(RichText::new(about).size(14.0).color(MUTED));
    ui.add_space(20.0);
    divider(ui);
    ui.add_space(20.0);
}

/// One choice of several, as a full-width bar with a radio dot; true when clicked.
fn radio_row(ui: &mut egui::Ui, selected: bool, label: &str) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::click());
    ui.painter().rect_filled(rect, 4.0, row_glow(ui, resp.id, RAIL, selected, resp.hovered()).0);
    let on = glow(ui, resp.id.with("dot"), selected);
    let dot = egui::pos2(rect.left() + 22.0, rect.center().y);
    ui.painter().circle_stroke(dot, 9.0, Stroke::new(2.0, MUTED.lerp_to_gamma(TEXT, on)));
    if on > 0.0 { ui.painter().circle_filled(dot, 5.0 * on, TEXT); }
    ui.painter().text(dot + vec2(22.0, 0.0), Align2::LEFT_CENTER, label, FontId::proportional(15.0), TEXT);
    ui.add_space(6.0);
    resp.clicked()
}

/// A settings tab in the left column (`thumb` draws what's behind the open one); Log Out is the red one.
fn nav_item(ui: &mut egui::Ui, label: &str, selected: bool, danger: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::click());
    let (hot, lit) = (glow(ui, resp.id.with("hot"), resp.hovered() && !selected), glow(ui, resp.id, selected || resp.hovered()));
    ui.painter().rect_filled(rect, 4.0, HOVER.gamma_multiply(hot));
    let color = if danger { DELETED } else { CHANNEL.lerp_to_gamma(TEXT, lit) };
    ui.painter().text(rect.left_center() + vec2(10.0, 0.0), Align2::LEFT_CENTER, label, FontId::proportional(16.0), color);
    resp
}

fn input(text: &mut String, w: f32) -> TextEdit<'_> {
    TextEdit::singleline(text).desired_width(w).margin(vec2(10.0, 8.0))
}

fn primary(text: &str, w: f32) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).strong().color(Color32::WHITE)).fill(ACCENT).min_size(vec2(w, 38.0))
}

/// A stable colour per name, so each person keeps theirs.
fn name_color(name: &str) -> Color32 {
    const COLORS: [Color32; 8] = [
        Color32::from_rgb(0x5c, 0xb8, 0xe6), Color32::from_rgb(0xe6, 0x7e, 0x5c), Color32::from_rgb(0x8f, 0xd1, 0x6a), Color32::from_rgb(0xd1, 0x7a, 0xd6),
        Color32::from_rgb(0xf0, 0xc2, 0x4f), Color32::from_rgb(0x4f, 0xd1, 0xb5), Color32::from_rgb(0xf0, 0x7a, 0x95), Color32::from_rgb(0x9a, 0x8c, 0xf0),
    ];
    COLORS[name.bytes().fold(0usize, |h, b| h.wrapping_mul(31).wrapping_add(b as usize)) % COLORS.len()]
}

fn initials(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    match words.as_slice() {
        [] => "?".into(),
        [one] => one.chars().take(2).collect(),
        [a, b, ..] => a.chars().take(1).chain(b.chars().take(1)).collect(),
    }
}

#[derive(Clone)]
struct MentionCandidate {
    id: String,
    name: String,
    username: String,
    avatar: String,
}

/// Lookup table for turning `@username` into `<@id>` on send: channel people first, then all known usernames.
fn mention_lookup(people: &[MentionCandidate], usernames: &HashMap<String, String>, users: &HashMap<String, (String, String)>) -> Vec<(String, String, String)> {
    let mut out: Vec<(String, String, String)> = people.iter().map(|p| (p.id.clone(), p.username.clone(), p.name.clone())).collect();
    let seen: HashSet<&str> = people.iter().map(|p| p.id.as_str()).collect();
    for (id, username) in usernames {
        if !seen.contains(id.as_str()) {
            let name = users.get(id).map_or_else(String::new, |u| u.0.clone());
            out.push((id.clone(), username.clone(), name));
        }
    }
    out
}

/// If the input ends in `@` (at the start or after whitespace) followed by a query with no spaces,
/// returns the byte index of `@` and matching indices into `people` (at most `max`).
fn suggest_mentions(text: &str, people: &[MentionCandidate], max: usize) -> Option<(usize, Vec<usize>)> {
    let at = text.rfind('@')?;
    if at > 0 && !text[..at].ends_with(char::is_whitespace) { return None; }
    let typed = &text[at + 1..];
    if typed.chars().any(|c| c.is_whitespace() || c == '<' || c == '>') { return None; }
    let q = typed.to_lowercase();
    if matches!(q.as_str(), "everyone" | "here") { return None; } // pressing Enter on @everyone / @here sends it as-is
    let mut ranked: Vec<(u8, usize, usize)> = people.iter().enumerate().filter_map(|(i, p)| {
        let u = p.username.to_lowercase();
        let n = p.name.to_lowercase();
        if q.is_empty() { return Some((0, u.len(), i)); }
        if !u.is_empty() && u.starts_with(&q) { Some((0, u.len(), i)) }
        else if n.starts_with(&q) { Some((1, n.len(), i)) }
        else if !u.is_empty() && u.contains(&q) { Some((2, u.len(), i)) }
        else if n.contains(&q) { Some((3, n.len(), i)) }
        else { None }
    }).collect();
    ranked.sort_by_key(|&(r, len, i)| (r, len, people[i].name.to_lowercase()));
    let ids: Vec<usize> = ranked.into_iter().take(max).map(|(_, _, i)| i).collect();
    (!ids.is_empty()).then_some((at, ids))
}

/// Replaces `@username` mentions outside backtick code spans with Discord's `<@id>` form so Discord actually pings them.
fn expand_mentions(text: &str, people: &[(String, String, String)]) -> String {
    text.split('`').enumerate().map(|(i, part)| if i % 2 == 0 { expand_mentions_text(part, people) } else { part.to_owned() })
        .collect::<Vec<_>>().join("`")
}

fn expand_mentions_text(text: &str, people: &[(String, String, String)]) -> String {
    let is_handle_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('@') {
        let before_ok = at == 0 || rest[..at].chars().next_back().is_some_and(|c| !is_handle_char(c) && c != '<');
        let after = &rest[at + 1..];
        let raw_len = after.find(|c: char| !is_handle_char(c)).unwrap_or(after.len());
        let token = &after[..raw_len];
        let lookup = |cand: &str| -> Option<&str> {
            if cand.is_empty() || cand.eq_ignore_ascii_case("everyone") || cand.eq_ignore_ascii_case("here") { return None; }
            people.iter().find(|(_, u, _)| !u.is_empty() && u.eq_ignore_ascii_case(cand))
                .or_else(|| people.iter().find(|(_, _, n)| !n.is_empty() && n.eq_ignore_ascii_case(cand)))
                .map(|(id, _, _)| id.as_str())
        };
        let matched = if before_ok && !token.is_empty() {
            if let Some(id) = lookup(token) {
                Some((token.len(), id))
            } else {
                let trimmed = token.trim_end_matches(['.', '-']);
                (trimmed.len() < token.len()).then(|| lookup(trimmed).map(|id| (trimmed.len(), id))).flatten()
            }
        } else { None };
        match matched {
            Some((len, id)) => {
                out.push_str(&rest[..at]);
                out.push_str("<@");
                out.push_str(id);
                out.push('>');
                rest = &after[len..];
            }
            None => {
                out.push_str(&rest[..at + 1]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Swaps the typed `:smi` (from `at`) for the picked emoji, then puts the cursor after it and the focus back in the box.
/// Free (not a method) so it can run while the server's emoji list is still borrowed.
fn complete_emoji(input: &mut String, pick: &mut usize, ctx: &egui::Context, id: egui::Id, at: usize, insert: &str) {
    input.truncate(at);
    input.push_str(insert);
    *pick = 0;
    if let Some(mut state) = TextEdit::load_state(ctx, id) {
        state.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(input.chars().count()))));
        state.store(ctx, id);
    }
    ctx.memory_mut(|m| m.request_focus(id));
}

fn composer_id() -> egui::Id {
    egui::Id::unique("composer")
}

/// The edit box of this message: its own id, so undo can't bring back another message's text.
fn edit_id(msg: &str) -> egui::Id {
    egui::Id::unique("edit").with(msg)
}

/// One of our messages being edited.
struct Edit {
    msg: String,
    start: String, // what the box opened with: saving that again changes nothing
    text: String,
}

/// What a message's text turns into while it's edited, as in Discord: a box with an emoji button, and how to finish below it.
fn edit_box(ui: &mut egui::Ui, e: &mut Edit) -> (Rect, Option<Action>) {
    let mut act = None;
    let frame = Frame::new().fill(INPUT).stroke(Stroke::new(1.0, CARD_EDGE)).corner_radius(8).inner_margin(Margin::symmetric(14, 10)).show(ui, |ui| ui.horizontal(|ui| {
        let text_w = ui.available_width() - 40.0;
        let new = ScrollArea::vertical().id_salt("edit").max_height(ui.ctx().content_rect().height() / 2.0).min_scrolled_height(0.0).max_width(text_w).show(ui, |ui| {
            let mut layouter = emoji_layouter;
            let out = TextEdit::multiline(&mut e.text).id(edit_id(&e.msg)).frame(Frame::NONE).desired_rows(1).desired_width(text_w).layouter(&mut layouter).show(ui);
            paint_input_emoji(ui, &out.galley, out.galley_pos, &e.text);
            out.response.gained_focus()
        }).inner;
        if ui.add(egui::Button::new(RichText::new("🙂").size(18.0).strong().color(CHANNEL)).frame(false)).clicked() { act = Some(Action::EditEmoji); }
        new
    }).inner);
    let rect = frame.response.rect;
    if frame.inner { ui.scroll_to_rect(rect, None); } // Up can open one that's scrolled out of view
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let small = |t: &str, color| RichText::new(t).size(12.0).color(color);
        ui.label(small("escape to ", TEXT));
        if ui.link(small("cancel", LINK)).clicked() { act = Some(Action::EditCancel); }
        ui.label(small(" • enter to ", TEXT));
        if ui.link(small("save", LINK)).clicked() { act = Some(Action::EditSave); }
    });
    (rect, act)
}

/// What a text box's autocomplete offers: people or emoji, whichever was being typed from `at`.
struct Suggest {
    at: usize,
    people: Vec<MentionCandidate>,
    emoji: Vec<shortcodes::Suggestion>,
}

impl Suggest {
    fn insert(&self, i: usize) -> String {
        match self.people.get(i) {
            Some(m) if !m.username.is_empty() => format!("@{} ", m.username),
            Some(m) => format!("<@{}> ", m.id),
            None => self.emoji[i].insert.clone(),
        }
    }
}

const EMOJI: &str = "😀 😃 😄 😁 😆 😅 😂 🤣 😊 😇 🙂 😉 😌 😍 🥰 😘 😋 😛 😜 🤪 😎 🤩 🥳 😏 😒 😞 😔 😟 😕 🙁 😣 😖 😫 😩 🥺 😢 😭 😤 😠 😡 🤯 😳 🥵 🥶 😱 😨 😰 😓 🤗 🤔 🤭 🤫 🤥 😶 😐 😑 😬 🙄 😯 😦 😮 😲 🥱 😴 🤤 😪 😵 🤐 🥴 🤢 🤮 🤧 😷 🤒 🤕 🤑 🤠 😈 👿 💀 ☠️ 💩 🤡 👻 👽 🤖 🎃 😺 😸 😹 😻 😼 😽 🙀 😿 😾 \
    👍 👎 👌 🤌 ✌️ 🤞 🤟 🤘 🤙 👈 👉 👆 👇 ☝️ ✋ 🤚 🖐️ 🖖 👋 🤝 🙏 👏 🙌 💪 🫡 🫶 👀 🧠 \
    ❤️ 🧡 💛 💚 💙 💜 🖤 🤍 🤎 💔 ❣️ 💕 💞 💓 💗 💖 💘 💝 💯 💢 💥 💫 💦 💨 🔥 ✨ ⭐ 🌟 ⚡ 🎉 🎊 🎁 🏆 🥇 ✅ ❌ ❓ ❗ 💤 🎵 🎶 \
    🐶 🐱 🐭 🐹 🐰 🦊 🐻 🐼 🐨 🐯 🦁 🐮 🐷 🐸 🐵 🐔 🐧 🐦 🦆 🦉 🐺 🐴 🦄 🐝 🦋 🐌 🐢 🐍 🐙 🦀 🐟 🐬 🐳 🦈 \
    🍎 🍊 🍋 🍌 🍉 🍇 🍓 🍒 🍑 🥭 🍍 🥥 🥑 🍆 🥕 🌽 🌶️ 🥔 🍞 🧀 🍖 🍗 🥩 🍔 🍟 🍕 🌭 🥪 🌮 🌯 🍜 🍣 🍩 🍪 🎂 🍰 🍫 🍿 ☕ 🍺 🍻 🥂 🍷";

/// Colour Twemoji picture for a Unicode emoji (from the exe, no network).
fn twemoji_image(emoji: &str, png: &'static [u8]) -> egui::Image<'static> {
    egui::Image::from_bytes(format!("bytes://twemoji/{emoji}.png"), png)
}

/// Text with every emoji (Unicode and custom) drawn as a colour image. `style` styles the text runs.
/// `wrap`: flowing message text, where an emoji-only message gets big emoji like Discord does.
fn rich_text(ui: &mut egui::Ui, text: &str, size: f32, wrap: bool, style: impl Fn(&str) -> RichText) {
    let segs = discord::segments(text);
    if let [Seg::Text(t)] = segs.as_slice() && !(wrap && t.contains("http")) {
        ui.add(if wrap { egui::Label::new(style(t)) } else { egui::Label::new(style(t)).truncate().selectable(false) }); // unselectable: lets clicks reach the row
        return;
    }
    let only_emoji = wrap && segs.iter().all(|s| !matches!(s, Seg::Text(t) if !t.trim().is_empty()));
    let e = if only_emoji { 44.0 } else { size * 1.3 };
    let row = |ui: &mut egui::Ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for s in segs {
            match s {
                Seg::Text(t) if wrap => for (link, part) in split_links(t) { // message bodies: links are blue and open the browser
                    if link { ui.hyperlink_to(RichText::new(part).size(size).color(LINK), part); }
                    else { ui.add(egui::Label::new(style(part)).extend().selectable(true)); }
                },
                Seg::Text(t) => { ui.add(egui::Label::new(style(t)).extend().selectable(false)); }
                Seg::Unicode(g) => if let Some(png) = discord::twemoji(g) { ui.add(twemoji_image(g, png).fit_to_exact_size(Vec2::splat(e))); },
                Seg::Emoji { name, url } => { ui.add(egui::Image::new(url).fit_to_exact_size(Vec2::splat(e))).on_hover_text(format!(":{name}:")); }
            }
        }
    };
    if wrap { ui.horizontal_wrapped(row); } else { ui.horizontal(|ui| row(ui)); }
}

/// A message's text with Discord's formatting drawn. `key` names the message, to remember which of its spoilers were opened;
/// `tail` adds what follows on the same line ("(edited)").
fn message_text(ui: &mut egui::Ui, key: &str, text: &str, size: f32, color: Color32, h24: bool, tail: impl FnOnce(&mut egui::Ui)) {
    use markdown::{Block, Span};
    let blocks = markdown::parse(text);
    // nothing but emoji: big ones, as Discord shows them
    let big = !blocks.is_empty() && blocks.iter().all(|b| matches!(b, Block::Text(s) if s.iter().all(|s| matches!(s, Span::Text(t, st)
        if st.spoiler.is_none() && discord::segments(t).iter().all(|g| !matches!(g, Seg::Text(t) if !t.trim().is_empty()))))));
    let draw = |ui: &mut egui::Ui, spans: &[Span], size: f32, color: Color32, bold: bool| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for s in spans { draw_span(ui, key, s, size, color, bold, if big { 44.0 } else { size * 1.3 }, h24); }
    };
    let (mut tail, count) = (Some(tail), blocks.len());
    for (n, b) in blocks.iter().enumerate() {
        match b {
            Block::Text(s) => { ui.horizontal_wrapped(|ui| {
                draw(ui, s, size, color, false);
                if n + 1 == count && let Some(t) = tail.take() { ui.add_space(4.0); t(ui); }
            }); }
            Block::Heading(level, s) => { ui.horizontal_wrapped(|ui| draw(ui, s, size * [1.5, 1.25, 1.1][*level as usize - 1], color, true)); }
            Block::Small(s) => { ui.horizontal_wrapped(|ui| draw(ui, s, size * 0.8, MUTED, false)); }
            Block::Quote(s) => {
                let r = ui.horizontal_top(|ui| { ui.add_space(12.0); ui.vertical(|ui| ui.horizontal_wrapped(|ui| draw(ui, s, size, color, false))); }).response.rect;
                ui.painter().rect_filled(Rect::from_min_size(r.min, vec2(4.0, r.height())), 2.0, Color32::from_rgb(0x65, 0x66, 0x6e));
            }
            Block::Bullet(indent, s) => { ui.horizontal_top(|ui| {
                ui.add_space(6.0 + 8.0 * *indent as f32);
                ui.label(RichText::new("•").size(size).color(color));
                ui.vertical(|ui| ui.horizontal_wrapped(|ui| draw(ui, s, size, color, false)));
            }); }
            Block::Code(code, Some(n)) if covered(ui, egui::Id::unique("spoiler").with((key, *n)), vec2(ui.available_width().min(760.0), code.lines().count() as f32 * 17.0 + 16.0)) => {}
            Block::Code(code, _) => { Frame::new().fill(SIDEBAR).stroke(Stroke::new(1.0, CARD_EDGE)).corner_radius(4).inner_margin(8).show(ui, |ui| {
                ui.set_width(ui.available_width().min(760.0));
                ui.add(egui::Label::new(RichText::new(markdown::plain(code)).monospace().size(size * 0.875).color(color)).wrap().selectable(true));
            }); }
        }
    }
    if let Some(t) = tail { ui.horizontal(t); } // no text, or it ended in a block
}

/// A cover over a spoiler that isn't text (a picture, a code block) until it's clicked. True: still covered.
fn covered(ui: &mut egui::Ui, id: egui::Id, size: Vec2) -> bool {
    if ui.data(|d| d.get_temp::<bool>(id).unwrap_or(false)) { return false; }
    let (rect, r) = ui.allocate_exact_size(size, Sense::click());
    ui.painter().rect_filled(rect, 6.0, SPOILER);
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, "SPOILER", FontId::proportional(14.0), TEXT);
    if r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() { ui.data_mut(|d| d.insert_temp(id, true)); }
    true
}

/// Scrolls to the message we jumped to (once: `since` is when that was) and tints it, through the shape kept behind it.
fn light_up(ui: &mut egui::Ui, bg: egui::layers::ShapeIdx, rect: Rect, since: Option<std::time::Instant>) {
    if since.is_none() { ui.scroll_to_rect(rect, Some(egui::Align::Center)); }
    let left = since.map_or(1.0, |t| ((2.0 - t.elapsed().as_secs_f32()) / 0.8).clamp(0.0, 1.0)); // of its 2 seconds, the last bit fades
    if left < 1.0 { ui.ctx().request_repaint(); }
    ui.painter().set(bg, egui::Shape::rect_filled(rect.expand2(vec2(16.0, 2.0)), 0.0, ACCENT.linear_multiply(0.25 * left)));
}

const SPOILER: Color32 = Color32::from_rgb(0x1f, 0x20, 0x24);

/// One piece of `message_text`. `emoji`: how big those are.
fn draw_span(ui: &mut egui::Ui, key: &str, span: &markdown::Span, size: f32, color: Color32, bold: bool, emoji: f32, h24: bool) {
    use markdown::Span;
    let (Span::Text(_, st) | Span::Link { style: st, .. } | Span::Time(_, _, st)) = span;
    let time = if let Span::Time(when, how, _) = span { fmt_stamp(*when, *how, h24) } else { String::new() };
    let spoiler = st.spoiler.map(|n| egui::Id::unique("spoiler").with((key, n)));
    if let Some(id) = spoiler && !ui.data(|d| d.get_temp::<bool>(id).unwrap_or(false)) { // not opened yet: a solid bar
        let text = match span { Span::Text(t, _) | Span::Link { text: t, .. } => t, Span::Time(..) => time.as_str() };
        let r = ui.add(egui::Label::new(RichText::new(text).size(size).color(SPOILER).background_color(SPOILER)).wrap().selectable(false).sense(Sense::click()));
        if r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() { ui.data_mut(|d| d.insert_temp(id, true)); }
        return;
    }
    let styled = |t: &str, color: Color32| {
        let mut r = RichText::new(t).size(size).color(color);
        if bold || st.bold { r = r.variation(b"wght", 700.0); }
        if st.italic { r = r.italics(); }
        if st.underline { r = r.underline(); }
        if st.strike { r = r.strikethrough(); }
        if st.code { r = r.monospace().size(size * 0.875).background_color(SIDEBAR); }
        else if spoiler.is_some() { r = r.background_color(SELECTED); }
        r
    };
    let label = |ui: &mut egui::Ui, text: RichText| ui.add(egui::Label::new(text).wrap().selectable(true));
    match span {
        Span::Text(t, _) if st.code => { label(ui, styled(&markdown::plain(t), color)); }
        Span::Text(t, _) => for seg in discord::segments(t) {
            match seg {
                Seg::Text(t) => for (link, part) in split_links(t) { // links are blue and open the browser
                    if link { ui.hyperlink_to(styled(part, LINK), part); } else { label(ui, styled(part, color)); }
                },
                Seg::Unicode(g) => if let Some(png) = discord::twemoji(g) { ui.add(twemoji_image(g, png).fit_to_exact_size(Vec2::splat(emoji))); },
                Seg::Emoji { name, url } => { ui.add(egui::Image::new(url).fit_to_exact_size(Vec2::splat(emoji))).on_hover_text(format!(":{name}:")); }
            }
        },
        Span::Link { text, url, .. } => { ui.hyperlink_to(styled(&markdown::plain(text), LINK), *url).on_hover_text(*url); } // says where it really goes
        Span::Time(when, ..) => { label(ui, styled(&time, color).background_color(SELECTED)).on_hover_text(fmt_full(*when, h24)); }
    }
}

/// The first line of a message without its formatting, for the line above a reply. Spoilers stay hidden.
fn one_line(text: &str, h24: bool) -> String {
    use markdown::{Block, Span};
    let Some(first) = markdown::parse(text).into_iter().next() else { return String::new() };
    let mut last = None; // the spoiler written last
    let line = match first {
        Block::Code(_, Some(_)) => "(spoiler)".to_owned(),
        Block::Code(c, None) => c.to_owned(),
        Block::Text(s) | Block::Heading(_, s) | Block::Small(s) | Block::Quote(s) | Block::Bullet(_, s) => s.iter().map(|s| match s {
            Span::Text(_, st) | Span::Link { style: st, .. } | Span::Time(_, _, st) if st.spoiler.is_some() =>
                if last.replace(st.spoiler) == Some(st.spoiler) { String::new() } else { "(spoiler)".to_owned() }, // once for all its pieces
            Span::Text(t, _) | Span::Link { text: t, .. } => (*t).to_owned(),
            Span::Time(when, how, _) => fmt_stamp(*when, *how, h24),
        }).collect(),
    };
    markdown::plain(line.lines().next().unwrap_or_default())
}

/// A <t:…> time written the way its letter asks for, in local time.
fn fmt_stamp(when: i64, how: char, h24: bool) -> String {
    if how == 'R' { return fmt_relative(when, chrono::Local::now().timestamp()); }
    let Some(t) = chrono::DateTime::from_timestamp(when, 0) else { return String::new() };
    t.with_timezone(&chrono::Local).format(match (how, h24) {
        ('t', true) => "%H:%M", ('t', false) => "%-I:%M %p",
        ('T', true) => "%H:%M:%S", ('T', false) => "%-I:%M:%S %p",
        ('d', _) => "%d/%m/%Y", ('D', _) => "%B %-d, %Y",
        ('F', _) => return fmt_full(when, h24),
        (_, true) => "%B %-d, %Y at %H:%M", (_, false) => "%B %-d, %Y at %-I:%M %p",
    }).to_string()
}

/// "in 5 minutes", "2 years ago".
fn fmt_relative(when: i64, now: i64) -> String {
    let d = when.saturating_sub(now).unsigned_abs();
    let (n, unit) = match d {
        0..60 => (d, "second"), 60..3600 => (d / 60, "minute"), 3600..86_400 => (d / 3600, "hour"),
        86_400..2_592_000 => (d / 86_400, "day"), 2_592_000..31_536_000 => (d / 2_592_000, "month"), _ => (d / 31_536_000, "year"),
    };
    let s = if n == 1 { "" } else { "s" };
    if when > now { format!("in {n} {unit}{s}") } else { format!("{n} {unit}{s} ago") }
}

/// When a Discord id was made, as a number: ids sort by time.
fn snowflake(id: &str) -> u64 { id.parse().unwrap_or(0) }

/// The popup under the header on the right (pins, search). True: its ✕ was clicked.
fn side_popup(ctx: &egui::Context, id: &str, title: &str, body: impl FnOnce(&mut egui::Ui)) -> bool {
    let mut close = false;
    let size = vec2(420.0_f32.min(ctx.content_rect().width() - 56.0), 460.0);
    egui::Window::new(id).id(egui::Id::unique(id)).fade_in(false).title_bar(false).resizable(false).collapsible(false)
        .anchor(Align2::RIGHT_TOP, vec2(-16.0, 56.0) /* just under the 48 px header */).fixed_size(size)
        .frame(Frame::new().fill(SIDEBAR).corner_radius(10).inner_margin(12).shadow(Shadow { offset: [0, 4], blur: 20, spread: 0, color: Color32::from_black_alpha(140) }))
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(title).strong().size(16.0).color(TEXT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(egui::Button::new(RichText::new("✕").color(MUTED)).frame(false)).on_hover_text("Close").clicked() { close = true; }
                });
            });
            ui.separator();
            body(ui);
        });
    close
}

/// A message in the pins or search popup. `place`: the channel it's in, if worth saying; `can_jump`: Dancord can show it there. True: Jump was clicked.
fn message_card(ui: &mut egui::Ui, m: &Msg, place: &str, can_jump: bool, h24: bool) -> bool {
    let mut jump = false;
    Frame::new().fill(MAIN).corner_radius(8).inner_margin(10).show(ui, |ui| {
        ui.set_width(ui.available_width());
        if !place.is_empty() { rich_text(ui, place, 12.0, false, |t| RichText::new(t).size(12.0).color(MUTED)); }
        ui.horizontal_top(|ui| {
            avatar(ui, &m.author, &m.avatar, 32.0, None, MAIN);
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    rich_text(ui, &m.author, 15.0, false, |t| RichText::new(t).strong().size(15.0).color(TEXT));
                    ui.label(RichText::new(fmt_time(m.when, h24)).small().color(MUTED));
                    jump = can_jump && ui.link(RichText::new("Jump").size(13.0)).clicked();
                });
                if !m.content.is_empty() { message_text(ui, &m.id, &m.content, 15.0, TEXT, h24, |_| {}); }
                if !m.media.is_empty() { ui.label(RichText::new(format!("📎 {} attachment(s)", m.media.len())).small().color(MUTED)); }
            });
        });
    });
    ui.add_space(6.0);
    jump
}

/// `<#id>` becomes #channel-name for channels in `guilds`.
fn name_channels_in(guilds: &[Guild], text: &mut String) {
    let mut from = 0; // past what's done: a "<#" that isn't a mention mustn't stop the ones after it
    while let Some(at) = text[from..].find("<#") {
        let start = from + at;
        from = start + 2;
        let Some(len) = text[start + 2..].find('>') else { break };
        let id = &text[start + 2..start + 2 + len];
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) { continue; }
        let found = guilds.iter().flat_map(|g| &g.channels).find(|c| c.id == id).map(|c| c.name.as_str());
        let name = match found {
            Some(n) if n.starts_with("# ") => n.replacen("# ", "#", 1),
            Some(n) => format!("#{}", n.trim_start_matches("🔊 ")),
            None => "#unknown-channel".to_owned(),
        };
        text.replace_range(start..start + 3 + len, &name);
        from = start + name.len();
    }
}

/// Text cut into (is a link, piece) runs: http:// and https:// links (even inside `<...>` or `(...)` or before punctuation)
/// are split cleanly so trailing punctuation isn't part of the URL.
fn split_links(t: &str) -> Vec<(bool, &str)> {
    let (mut out, mut start, mut at) = (Vec::new(), 0, 0);
    for word in t.split_inclusive(char::is_whitespace) {
        let w = word.trim_end();
        if let Some((pre, url, _)) = plugins::peel_url(w) {
            let url_at = at + pre.len();
            if url_at > start { out.push((false, &t[start..url_at])); }
            out.push((true, url));
            start = url_at + url.len(); // trailing punctuation and whitespace join the next plain run
        }
        at += word.len();
    }
    if t.len() > start { out.push((false, &t[start..])); }
    out
}

/// Message-box layout: emoji glyphs are laid out invisibly (keeping one glyph's width) so
/// `paint_input_emoji` can draw the colour picture on top. Text boxes can only hold font glyphs.
fn emoji_layouter(ui: &egui::Ui, buf: &dyn egui::TextBuffer, wrap_width: f32) -> Arc<egui::Galley> {
    use unicode_segmentation::UnicodeSegmentation;
    let font = TextStyle::Body.resolve(ui.style());
    let line_height = Some(ui.fonts_mut(|f| f.row_height(&font))); // the tiny font below mustn't shrink rows
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = wrap_width;
    job.keep_trailing_whitespace = true; // as egui's own layouter: hiding it feels weird while typing
    let mut add = |s: &str, font_id: FontId, color: Color32| {
        if !s.is_empty() { job.append(s, 0.0, egui::TextFormat { font_id, color, line_height, ..Default::default() }); }
    };
    let (text, mut start) = (buf.as_str(), 0);
    for (i, g) in text.grapheme_indices(true) {
        if discord::twemoji(g).is_none() { continue; }
        add(&text[start..i], font.clone(), TEXT);
        let first = g.chars().next().map_or(0, char::len_utf8);
        add(&g[..first], font.clone(), Color32::TRANSPARENT);
        add(&g[first..], FontId::proportional(0.5), Color32::TRANSPARENT); // rest of 👨‍👩‍👧, skin tones, flags: no room
        start = i + g.len();
    }
    add(&text[start..], font, TEXT);
    ui.fonts_mut(|f| f.layout_job(job))
}

/// Paints the Twemoji picture over each emoji `emoji_layouter` hid.
fn paint_input_emoji(ui: &egui::Ui, galley: &egui::Galley, origin: egui::Pos2, text: &str) {
    use egui::text::CCursor;
    use unicode_segmentation::UnicodeSegmentation;
    let mut chars = 0;
    for g in text.graphemes(true) {
        if let Some(png) = discord::twemoji(g) {
            let at = galley.pos_from_cursor(CCursor::new(chars));
            let size = at.height() * 0.95;
            let rect = Rect::from_min_size(egui::pos2(at.left(), at.center().y - size / 2.0), Vec2::splat(size));
            twemoji_image(g, png).paint_at(ui, rect.translate(origin.to_vec2()));
        }
        chars += g.chars().count();
    }
}


/// The local date at `when`, and the timestamps that share it: asking Windows for the time zone is slow, so once a day will do.
fn local_day(when: i64) -> Option<(chrono::NaiveDate, std::ops::Range<i64>)> {
    let d = chrono::DateTime::from_timestamp(when, 0)?.with_timezone(&chrono::Local).date_naive();
    let midnight = |d: chrono::NaiveDate| d.and_hms_opt(0, 0, 0)?.and_local_timezone(chrono::Local).single().map(|t| t.timestamp());
    // a clock change at midnight leaves no single one: then this timestamp alone
    Some((d, midnight(d).zip(d.succ_opt().and_then(midnight)).map_or(when..when + 1, |(a, b)| a..b)))
}

/// "Today at 14:05", "Yesterday at 2:05 PM", or "Nov 28, 14:05", in local time.
fn fmt_time(when: i64, h24: bool) -> String {
    let Some(t) = chrono::DateTime::from_timestamp(when, 0) else { return String::new() };
    let t = t.with_timezone(&chrono::Local);
    let clock = t.format(if h24 { "%H:%M" } else { "%-I:%M %p" });
    let days = (chrono::Local::now().date_naive() - t.date_naive()).num_days();
    match days {
        0 => format!("Today at {clock}"),
        1 => format!("Yesterday at {clock}"),
        _ => format!("{}, {clock}", t.format("%b %-d")),
    }
}

/// "Sunday, December 13, 2026 at 2:05 PM", in local time.
fn fmt_full(when: i64, h24: bool) -> String {
    let Some(t) = chrono::DateTime::from_timestamp(when, 0) else { return String::new() };
    t.with_timezone(&chrono::Local).format(if h24 { "%A, %B %-d, %Y at %H:%M" } else { "%A, %B %-d, %Y at %-I:%M %p" }).to_string()
}

fn fmt_size(bytes: u64) -> String {
    match bytes {
        0 => String::new(),
        b if b < 1024 => format!("{b} bytes"),
        b if b < 1024 * 1024 => format!("{:.1} KB", b as f64 / 1024.0),
        b => format!("{:.2} MB", b as f64 / (1024.0 * 1024.0)),
    }
}

/// System messages (calls, joins, pins, …) as one line, or None for normal messages.
fn system_line(m: &Msg) -> Option<String> {
    let who = &m.author;
    Some(match m.kind {
        0 | 19 | 20 | 23 => return None, // normal, reply, slash command, context-menu command
        1 => format!("{who} added someone to the group."),
        2 => format!("{who} left or removed someone from the group."),
        3 => format!("{who} started a call."),
        4 => format!("{who} changed the channel name: {}", m.content),
        5 => format!("{who} changed the channel icon."),
        6 => format!("{who} pinned a message to this channel."),
        7 => format!("{who} joined the server."),
        8 | 9 | 10 | 11 => format!("{who} boosted the server!"),
        _ if m.content.is_empty() => format!("{who} did something Dancord doesn't show yet."),
        _ => return None,
    })
}

fn capitalise(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

/// The same CDN picture at full size, for the viewer.
fn big(url: &str) -> String {
    match url.split_once("size=") {
        Some((head, tail)) => format!("{head}size=1024{}", &tail[tail.find('&').unwrap_or(tail.len())..]),
        None => url.to_owned(),
    }
}

/// PlatformIndicators: where someone is signed in.
fn platform_icons(ui: &mut egui::Ui, p: &discord::Presence) {
    for platform in &p.platforms {
        let (emoji, label) = match platform.as_str() { "desktop" => ("🖥️", "Desktop"), "mobile" => ("📱", "Mobile"), _ => ("🌐", "Web") };
        let Some(png) = discord::twemoji(emoji) else { continue };
        ui.add(twemoji_image(emoji, png).fit_to_exact_size(Vec2::splat(14.0))).on_hover_text(label);
    }
}

fn status_color(status: &str) -> Color32 {
    match status {
        "online" => ONLINE,
        "idle" => Color32::from_rgb(0xf0, 0xb2, 0x32),
        "dnd" => Color32::from_rgb(0xed, 0x42, 0x45),
        _ => Color32::from_rgb(0x80, 0x84, 0x8e), // offline / invisible
    }
}

fn status_label(status: &str) -> &'static str {
    match status { "online" => "Online", "idle" => "Idle", "dnd" => "Do Not Disturb", "invisible" => "Invisible", _ => "Offline" }
}

/// Picture (or initial) in a circle, with a status dot cut into the corner when the status is known.
/// `bg` is the colour behind the avatar, used for the dot's ring.
fn paint_avatar(ui: &egui::Ui, rect: Rect, name: &str, url: &str, status: Option<&str>, bg: Color32) {
    let size = rect.width();
    let pic = egui::Image::new(url).corner_radius((size / 2.0) as u8);
    let t = faded(ui, &pic, url, rect.size());
    if t < 1.0 {
        ui.painter().circle_filled(rect.center(), size / 2.0, name_color(name).linear_multiply(0.85 * (1.0 - t)));
        let first: String = name.chars().take(1).flat_map(char::to_uppercase).collect();
        ui.painter().text(rect.center(), Align2::CENTER_CENTER, first, FontId::proportional(size * 0.45), Color32::WHITE.gamma_multiply(1.0 - t));
    }
    if t > 0.0 { pic.tint(Color32::WHITE.gamma_multiply(t)).paint_at(ui, rect); }
    if let Some(st) = status {
        let r = (size * 0.16).max(4.0);
        let c = rect.right_bottom() - Vec2::splat(r * 0.9);
        ui.painter().circle_filled(c, r + 2.5, bg);
        ui.painter().circle_filled(c, r, status_color(st));
    }
}

fn avatar(ui: &mut egui::Ui, name: &str, url: &str, size: f32, status: Option<&str>, bg: Color32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    paint_avatar(ui, rect, name, url, status, bg);
    resp
}

fn fmt_secs(s: f32) -> String {
    format!("{}:{:02}", s as u32 / 60, s as u32 % 60)
}

#[derive(Default)]
struct CallClicks {
    mute: bool,
    deaf: bool,
    share: bool,
    camera: bool,
    leave: bool,
    watch: Option<String>, // user whose stream to watch
    menu: Option<(String, egui::Pos2)>, // right-clicked person: their menu (with User Volume)
}

/// Red "LIVE" pill, centred on `at`, like Discord's streaming badge.
fn live_badge(ui: &egui::Ui, at: egui::Pos2) {
    let r = Rect::from_center_size(at, vec2(30.0, 13.0));
    ui.painter().rect_filled(r, 4.0, Color32::from_rgb(0xed, 0x42, 0x45));
    ui.painter().text(r.center(), Align2::CENTER_CENTER, "LIVE", FontId::proportional(9.5), Color32::WHITE);
}

/// A Go Live stream (ours or one we watch) and its own media connection.
struct StreamConn {
    key: String,
    rtc: Option<String>,              // media server id, from STREAM_CREATE
    server: Option<(String, String)>, // (endpoint, token), from STREAM_SERVER_UPDATE
    conn: Option<call::Call>,
}

/// The Go Live picker while it's open: what's on offer and what's picked.
struct GoLive {
    share: call::Share,
    displays: Vec<(u32, String)>, // xcap monitor id, name
    windows: Vec<call::Source>,   // Source::Window, each
}

impl StreamConn {
    fn new(key: String) -> Self { StreamConn { key, rtc: None, server: None, conn: None } }
    fn stop(self) { if let Some(c) = self.conn { c.stop.store(true, Ordering::Relaxed); } }
}

/// The right-click menu of one message.
struct MsgMenu {
    id: String,
    own: bool,
    content: String, // as shown: what Copy Text copies
    author: String,
    pos: egui::Pos2,
    video_link: Option<String>, // set when right-clicking a video attachment/embed
}

/// What was right-clicked, for its menu.
#[derive(Clone)]
enum Target {
    Dm { id: String, user: String, group: bool }, // user: the other person (1:1 DMs)
    Channel { id: String, guild: String, voice: bool },
    Guild(usize),
    User { id: String },
    Me, // our own name at the bottom left: status
}

/// The Server Settings dialog: what's typed into it.
struct ServerSettings {
    guild: String, // the server's id
    name: String,
    nick: String,  // our nickname there; left empty: unchanged
    saved: bool,   // Save was just clicked: says so until something changes
}

struct CtxMenu {
    target: Target,
    pos: egui::Pos2,
    confirm: Option<&'static str>, // the row clicked once that asks twice (Leave Group, Block, …): the next click does it
}

const MENU: Color32 = Color32::from_rgb(0x28, 0x29, 0x2e);

/// Discord's right-click menus: a dark rounded card at `pos`, kept on screen.
fn menu_card<R>(ctx: &egui::Context, id: &str, pos: egui::Pos2, body: impl FnOnce(&mut egui::Ui) -> R) -> egui::InnerResponse<R> {
    egui::Area::new(egui::Id::unique(id)).fade_in(false).fixed_pos(pos).order(egui::Order::Foreground).constrain(true).show(ctx, |ui| {
        Frame::new().fill(MENU).stroke(Stroke::new(1.0, BORDER)).corner_radius(8).inner_margin(6)
            .shadow(Shadow { offset: [0, 4], blur: 16, spread: 0, color: Color32::from_black_alpha(150) })
            .show(ui, |ui| { ui.set_width(200.0); ui.spacing_mut().item_spacing.y = 2.0; body(ui) }).inner
    })
}

/// Escape, or a press outside the menu. `contains_pointer` won't do: it's false over the menu's own rows, so pressing one closed it unclicked.
fn menu_dismissed(card: &egui::Response) -> bool {
    let (pressed, escape) = card.ctx.input(|i| (i.pointer.any_pressed(), i.key_pressed(Key::Escape)));
    escape || pressed && !card.container_contains_pointer()
}

/// One menu row; `danger` ones are red (and fill red on hover), like Leave Group.
fn menu_item(ui: &mut egui::Ui, label: &str, danger: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::click());
    let hot = resp.hovered();
    if hot { ui.painter().rect_filled(rect, 4.0, if danger { DELETED } else { SELECTED }); }
    let color = if danger && !hot { DELETED } else { TEXT };
    ui.painter().text(rect.left_center() + vec2(8.0, 0.0), Align2::LEFT_CENTER, label, FontId::proportional(14.0), color);
    resp.clicked()
}

fn menu_sep(ui: &mut egui::Ui) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 9.0), Sense::hover());
    ui.painter().hline(r.x_range().shrink(4.0), r.center().y, Stroke::new(1.0, LINE));
}

/// What a click in the message list asks for.
enum Action {
    Voice(String),        // play / stop a voice message
    Seek(String, f32),    // jump to that fraction of an audio file, starting it if it isn't playing
    Video(String),        // play / pause this video file in place
    VideoFullscreen(String), // open this video in fullscreen
    VideoMenu(String),    // right-clicked a video: open the message menu with video options
    View(String, String), // open (picture, link) in the in-app viewer
    React(String, String, bool), // (message, emoji key, add)
    Jump(String),                // scroll to this message (the one a reply answers)
    Older(String),               // load messages before this id
    Menu(MsgMenu),               // right-clicked a message
    Profile(String),             // open this user's profile card
    Reply(String, String),       // (message, author): answer it
    UserMenu(String),            // right-clicked an author: their menu
    Join(String),                // join by this invite code
    EditStart(String),           // edit this message of ours
    EditSave,                    // the open edit: save it
    EditCancel,                  // … or drop it
    EditEmoji,                   // … or pick an emoji for it
    GoTo(String),                // open this server (an invite to one already joined)
}

/// 1234567 as "1,234,567", as Discord writes member counts.
fn fmt_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 { out.push(','); }
        out.push(c);
    }
    out
}

/// Discord's invite card, under a message with an invite link (and in Join a Server): where it leads (picture, name,
/// how many are online and in it) and Join, or Joined for a server you're already in (which opens it). `state`: None
/// while it loads.
fn invite_card(ui: &mut egui::Ui, code: &str, state: Option<&Result<discord::Invite, String>>, joined: bool, joining: bool) -> Option<Action> {
    let mut act = None;
    Frame::new().fill(INPUT).stroke(Stroke::new(1.0, CARD_EDGE)).corner_radius(8).inner_margin(14).show(ui, |ui| {
        ui.set_max_width(420.0);
        ui.label(RichText::new("YOU'VE BEEN INVITED TO JOIN").size(12.0).strong().color(MUTED));
        ui.add_space(8.0);
        match state {
            None => { ui.horizontal(|ui| { ui.spinner(); ui.label(RichText::new("Loading invite…").color(MUTED)); }); }
            Some(Err(e)) => {
                ui.label(RichText::new("Invalid Invite").size(16.0).strong().color(TEXT));
                ui.label(RichText::new(e).color(MUTED));
            }
            Some(Ok(inv)) => { ui.horizontal(|ui| {
                avatar(ui, &inv.name, &inv.icon, 50.0, None, INPUT);
                ui.vertical(|ui| {
                    rich_text(ui, &inv.name, 16.0, false, |t| RichText::new(t).strong().size(16.0).color(TEXT));
                    if inv.members > 0 {
                        ui.horizontal(|ui| {
                            let dot = |ui: &mut egui::Ui, color| { let (r, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover()); ui.painter().circle_filled(r.center(), 4.0, color); };
                            dot(ui, ONLINE);
                            ui.label(RichText::new(format!("{} Online", fmt_count(inv.online))).size(13.0).color(MUTED));
                            ui.add_space(6.0);
                            dot(ui, MUTED);
                            ui.label(RichText::new(format!("{} Members", fmt_count(inv.members))).size(13.0).color(MUTED));
                        });
                    }
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let text = if joined { "Joined" } else if joining { "Joining…" } else { "Join" };
                    let b = egui::Button::new(RichText::new(text).strong().color(Color32::WHITE)).fill(ONLINE).min_size(vec2(76.0, 38.0));
                    if ui.add_enabled(!joining, b).clicked() {
                        act = Some(if joined { Action::GoTo(inv.guild_id.clone()) } else { Action::Join(code.to_owned()) });
                    }
                });
            }); }
        }
    });
    act
}

/// Video player bottom control bar (inline or fullscreen): progress bar, play/pause, time, mute + volume slider, fullscreen toggle.
fn video_controls_bar(ui: &mut egui::Ui, bar_rect: Rect, v: &video::Video, vol: &mut (f32, f32), fullscreen: bool) -> (bool, bool) {
    let p = ui.painter();
    let r = if fullscreen { 0 } else { 6 };
    p.rect_filled(bar_rect, CornerRadius { nw: 0, ne: 0, sw: r, se: r }, Color32::from_black_alpha(195));
    let (pos, dur) = (v.pos_ms.load(Ordering::Relaxed) as f32, v.dur_ms.load(Ordering::Relaxed).max(1) as f32);
    let prog = Rect::from_min_max(bar_rect.min, egui::pos2(bar_rect.right(), bar_rect.top() + 3.0));
    p.rect_filled(prog, 0.0, Color32::from_white_alpha(45));
    p.rect_filled(Rect::from_min_size(prog.min, vec2(prog.width() * (pos / dur).min(1.0), 3.0)), 0.0, ACCENT);

    let row_rect = Rect::from_min_max(egui::pos2(bar_rect.left() + 8.0, bar_rect.top() + 4.0), egui::pos2(bar_rect.right() - 8.0, bar_rect.bottom() - 2.0));
    let (mut toggle_fs, mut dragging) = (false, false);
    let mut child = ui.new_child(UiBuilder::new().max_rect(row_rect).layout(egui::Layout::left_to_right(egui::Align::Center)));
    child.spacing_mut().item_spacing.x = 6.0;
    // Play / pause
    let paused = v.paused.load(Ordering::Relaxed);
    let (pr, presp) = child.allocate_exact_size(Vec2::splat(24.0), Sense::click());
    let (pc, pcol) = (pr.center(), if presp.hovered() { Color32::WHITE } else { TEXT });
    if paused {
        child.painter().add(egui::Shape::convex_polygon(vec![pc + vec2(-4.0, -6.0), pc + vec2(6.0, 0.0), pc + vec2(-4.0, 6.0)], pcol, Stroke::NONE));
    } else {
        for dx in [-3.5, 3.5] { child.painter().rect_filled(Rect::from_center_size(pc + vec2(dx, 0.0), vec2(3.0, 11.0)), 1.0, pcol); }
    }
    if presp.on_hover_text(if paused { "Play" } else { "Pause" }).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
        v.paused.fetch_xor(true, Ordering::Relaxed);
    }
    // Timestamp (when there's room)
    if bar_rect.width() >= 230.0 {
        let time = format!("{} / {}", fmt_secs(pos / 1000.0), fmt_secs(dur / 1000.0));
        child.label(RichText::new(time).size(if fullscreen { 13.0 } else { 11.5 }).color(TEXT));
    }
    // Right side (right-to-left): fullscreen toggle, volume slider, mute/speaker toggle
    child.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (fr, fresp) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::click());
        let (c, st) = (fr.center(), Stroke::new(1.8, if fresp.hovered() { Color32::WHITE } else { TEXT }));
        let fp = ui.painter();
        for (sx, sy) in [(-1.0f32, -1.0f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
            if fullscreen {
                let corner = c + vec2(sx * 2.5, sy * 2.5);
                fp.line_segment([corner, corner + vec2(sx * 4.5, 0.0)], st);
                fp.line_segment([corner, corner + vec2(0.0, sy * 4.5)], st);
            } else {
                let corner = c + vec2(sx * 6.5, sy * 6.5);
                fp.line_segment([corner, corner + vec2(-sx * 4.0, 0.0)], st);
                fp.line_segment([corner, corner + vec2(0.0, -sy * 4.0)], st);
            }
        }
        if fresp.on_hover_text(if fullscreen { "Exit fullscreen (Esc)" } else { "Fullscreen" }).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
            toggle_fs = true;
        }
        // Volume slider
        let sw = if fullscreen { 100.0 } else if bar_rect.width() >= 280.0 { 64.0 } else { 44.0 };
        let (sr, sresp) = ui.allocate_exact_size(vec2(sw, 20.0), Sense::click_and_drag());
        if sresp.clicked() || sresp.dragged() {
            if let Some(pos) = sresp.interact_pointer_pos() {
                let t = ((pos.x - (sr.left() + 4.0)) / (sr.width() - 8.0).max(1.0)).clamp(0.0, 1.0);
                vol.0 = t;
                if t > 0.01 { vol.1 = t; }
                v.volume.store(vol.0.to_bits(), Ordering::Relaxed);
            }
        }
        dragging = sresp.dragged();
        let sp = ui.painter();
        let track = Rect::from_min_max(egui::pos2(sr.left() + 4.0, sr.center().y - 2.0), egui::pos2(sr.right() - 4.0, sr.center().y + 2.0));
        sp.rect_filled(track, 2.0, Color32::from_white_alpha(70));
        let fill_w = track.width() * vol.0.clamp(0.0, 1.0);
        sp.rect_filled(Rect::from_min_size(track.min, vec2(fill_w, 4.0)), 2.0, Color32::WHITE);
        let knob = egui::pos2(track.left() + fill_w, track.center().y);
        sp.circle_filled(knob, if sresp.hovered() || dragging { 5.5 } else { 4.5 }, Color32::WHITE);
        sresp.on_hover_text(format!("Volume {}%", (vol.0 * 100.0).round() as u32)).on_hover_cursor(egui::CursorIcon::PointingHand);
        // Mute / speaker toggle
        let (mr, mresp) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::click());
        let muted = vol.0 <= 0.001;
        let (mc, mcol) = (mr.center(), if mresp.hovered() { Color32::WHITE } else { TEXT });
        let mp = ui.painter();
        mp.rect_filled(Rect::from_center_size(mc + vec2(-5.0, 0.0), vec2(4.0, 6.0)), 1.0, mcol);
        mp.add(egui::Shape::convex_polygon(vec![mc + vec2(-3.0, -3.0), mc + vec2(2.0, -7.0), mc + vec2(2.0, 7.0), mc + vec2(-3.0, 3.0)], mcol, Stroke::NONE));
        if muted {
            mp.line_segment([mc + vec2(4.0, -3.5), mc + vec2(9.0, 3.5)], Stroke::new(1.8, DELETED));
            mp.line_segment([mc + vec2(9.0, -3.5), mc + vec2(4.0, 3.5)], Stroke::new(1.8, DELETED));
        } else {
            mp.line_segment([mc + vec2(4.5, -2.5), mc + vec2(5.5, 0.0)], Stroke::new(1.5, mcol));
            mp.line_segment([mc + vec2(5.5, 0.0), mc + vec2(4.5, 2.5)], Stroke::new(1.5, mcol));
            if vol.0 > 0.45 {
                mp.line_segment([mc + vec2(7.0, -4.5), mc + vec2(8.5, 0.0)], Stroke::new(1.5, mcol));
                mp.line_segment([mc + vec2(8.5, 0.0), mc + vec2(7.0, 4.5)], Stroke::new(1.5, mcol));
            }
        }
        if mresp.on_hover_text(if muted { "Unmute" } else { "Mute" }).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
            if muted { vol.0 = if vol.1 > 0.05 { vol.1 } else { 1.0 }; }
            else { vol.1 = vol.0; vol.0 = 0.0; }
            v.volume.store(vol.0.to_bits(), Ordering::Relaxed);
        }
    });
    (toggle_fs, dragging)
}

/// One attachment or embed. Returns what was clicked, if anything.
fn media_ui(ui: &mut egui::Ui, media: &Media, playing: Option<&voice::Playing>, video: Option<&video::Video>,
    vid_vol: &mut (f32, f32), vid_drag: bool, vid_drag_now: &mut bool) -> Option<Action> {
    let open = |ui: &egui::Ui, link: &str| ui.ctx().open_url(egui::OpenUrl::new_tab(link));
    match media {
        Media::Spoiler(inside) => return media_ui(ui, inside, playing, video, vid_vol, vid_drag, vid_drag_now), // opened
        Media::Image { url, full, w, h, link } => {
            let (dw, dh) = discord::fit(*w, *h);
            let pic = egui::Image::new(url.as_str()).fit_to_exact_size(vec2(dw, dh)).corner_radius(6).sense(Sense::click());
            let (t, back) = (faded(ui, &pic, url, vec2(dw, dh)), ui.painter().add(egui::Shape::Noop));
            let r = ui.add(if t > 0.0 { pic.tint(Color32::WHITE.gamma_multiply(t)) } else { pic }); // not here yet: a spinner
            if t < 1.0 { ui.painter().set(back, egui::Shape::rect_filled(r.rect, 6.0, INPUT.gamma_multiply(1.0 - t))); }
            if r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() { return Some(Action::View(full.clone(), link.clone())); }
        }
        Media::Video { thumb, src, w, h, link } => {
            let (dw, dh) = discord::fit(*w, *h);
            let (rect, _) = ui.allocate_exact_size(vec2(dw, dh), Sense::hover());
            let me = video.filter(|v| !src.is_empty() && &v.url == src && !v.done.load(Ordering::Relaxed));
            ui.painter().rect_filled(rect, 6.0, if me.is_some() { Color32::BLACK } else { INPUT });
            match me {
                Some(v) if v.started.load(Ordering::Relaxed) => { egui::Image::new(&v.tex).fit_to_exact_size(rect.size()).paint_at(ui, rect); }
                _ => if !thumb.is_empty() { egui::Image::new(thumb.as_str()).corner_radius(6).paint_at(ui, rect); },
            }
            let (c, p) = (rect.center(), ui.painter());
            match me {
                Some(v) if !v.started.load(Ordering::Relaxed) => { egui::Spinner::new().size(36.0).paint_at(ui, Rect::from_center_size(c, Vec2::splat(36.0))); }
                Some(v) if !v.paused.load(Ordering::Relaxed) => {}
                _ => { // play button over the still, or while paused
                    p.circle_filled(c, 26.0, Color32::from_black_alpha(170));
                    p.add(egui::Shape::convex_polygon(vec![c + vec2(-8.0, -12.0), c + vec2(13.0, 0.0), c + vec2(-8.0, 12.0)], Color32::WHITE, Stroke::NONE));
                }
            }
            let show_bar = me.is_some_and(|v| ui.rect_contains_pointer(rect) || v.paused.load(Ordering::Relaxed) || vid_drag);
            let bar_h = 34.0_f32.min(rect.height());
            let bar_rect = Rect::from_min_max(egui::pos2(rect.left(), rect.bottom() - bar_h), rect.max);
            let body_rect = if show_bar { Rect::from_min_max(rect.min, egui::pos2(rect.right(), bar_rect.top())) } else { rect };
            if let Some(v) = me {
                if show_bar {
                    let (toggle_fs, dragging) = video_controls_bar(ui, bar_rect, v, vid_vol, false);
                    if dragging { *vid_drag_now = true; }
                    if toggle_fs { return Some(Action::VideoFullscreen(src.clone())); }
                } else { // thin progress bar along the bottom edge while controls are hidden
                    let (pos, dur) = (v.pos_ms.load(Ordering::Relaxed) as f32, v.dur_ms.load(Ordering::Relaxed).max(1) as f32);
                    let bar = Rect::from_min_max(egui::pos2(rect.left(), rect.bottom() - 4.0), rect.max);
                    p.rect_filled(bar, 0.0, Color32::from_black_alpha(140));
                    p.rect_filled(Rect::from_min_size(bar.min, vec2(bar.width() * (pos / dur).min(1.0), 4.0)), 0.0, ACCENT);
                }
            }
            let shift = ui.input(|i| i.modifiers.shift);
            let r = ui.interact(body_rect, ui.scope_id().with(("vid", src, link)), Sense::click())
                .on_hover_text(if src.is_empty() { "Open video · right-click for more" } else { "Play here · Shift-click to download · right-click for more" })
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if r.secondary_clicked() { return Some(Action::VideoMenu(link.clone())); }
            if r.clicked() && (src.is_empty() || shift) { open(ui, link); }
            else if r.clicked() { return Some(Action::Video(src.clone())); }
        }
        Media::Voice { url, secs, wave } => {
            let me = playing.filter(|p| &p.url == url);
            let pos = me.map_or(0.0, |p| p.pos_ms.load(Ordering::Relaxed) as f32 / 1000.0);
            let mut clicked = false;
            Frame::new().fill(INPUT).corner_radius(22).inner_margin(Margin::symmetric(8, 6)).show(ui, |ui| ui.horizontal(|ui| {
                let (r, resp) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
                let (c, p) = (r.center(), ui.painter());
                p.circle_filled(c, 16.0, ACCENT);
                if me.is_some() { // pause bars
                    for dx in [-4.0, 4.0] { p.rect_filled(Rect::from_center_size(c + vec2(dx, 0.0), vec2(4.0, 12.0)), 1.0, Color32::WHITE); }
                } else {
                    p.add(egui::Shape::convex_polygon(vec![c + vec2(-4.0, -7.0), c + vec2(7.0, 0.0), c + vec2(-4.0, 7.0)], Color32::WHITE, Stroke::NONE));
                }
                clicked = resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked();
                const BARS: usize = 40;
                let (wr, _) = ui.allocate_exact_size(vec2(BARS as f32 * 4.0, 28.0), Sense::hover());
                let played = if *secs > 0.0 { pos / secs } else { 0.0 };
                for i in 0..BARS {
                    let amp = wave.get(i * wave.len() / BARS).map_or(0.3, |&a| a as f32 / 255.0);
                    let bar = Rect::from_center_size(egui::pos2(wr.left() + i as f32 * 4.0 + 2.0, wr.center().y), vec2(2.5, (amp * 26.0).max(3.0)));
                    ui.painter().rect_filled(bar, 1.0, if (i as f32 + 0.5) / BARS as f32 <= played { TEXT } else { MUTED });
                }
                ui.label(RichText::new(fmt_secs(if me.is_some() { pos } else { *secs })).small().color(MUTED));
            }));
            if clicked { return Some(Action::Voice(url.clone())); }
        }
        Media::File { name, url, size } => { // a file card, like Discord's
            Frame::new().fill(INPUT).corner_radius(8).inner_margin(16).stroke(Stroke::new(1.0, CARD_EDGE)).show(ui, |ui| ui.horizontal(|ui| {
                ui.set_width(300.0);
                if let Some(png) = discord::twemoji("📄") { ui.add(twemoji_image("📄", png).fit_to_exact_size(Vec2::splat(30.0))); }
                ui.vertical(|ui| {
                    ui.hyperlink_to(RichText::new(if name.is_empty() { "file" } else { name.as_str() }).strong(), url).on_hover_text("Download");
                    ui.label(RichText::new(fmt_size(*size)).small().color(MUTED));
                });
            }));
        }
        Media::Audio { name, url, size } => { // a file card with a player, like Discord's
            let me = playing.filter(|p| &p.url == url);
            let (pos, len) = me.map_or((0.0, 0.0), |p| (p.pos_ms.load(Ordering::Relaxed) as f32 / 1000.0, p.len_ms.load(Ordering::Relaxed) as f32 / 1000.0));
            let (mut clicked, mut seek) = (false, None);
            Frame::new().fill(INPUT).corner_radius(8).inner_margin(12).stroke(Stroke::new(1.0, CARD_EDGE)).show(ui, |ui| ui.vertical(|ui| {
                ui.set_width(460.0);
                ui.horizontal(|ui| {
                    if let Some(png) = discord::twemoji("🎵") { ui.add(twemoji_image("🎵", png).fit_to_exact_size(Vec2::splat(26.0))); }
                    ui.vertical(|ui| {
                        ui.hyperlink_to(RichText::new(if name.is_empty() { "audio" } else { name.as_str() }).strong(), url).on_hover_text("Download");
                        ui.label(RichText::new(fmt_size(*size)).small().color(MUTED));
                    });
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let (r, resp) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::click());
                    let (c, p) = (r.center(), ui.painter());
                    p.circle_filled(c, 14.0, ACCENT);
                    if me.is_some() {
                        for dx in [-3.5, 3.5] { p.rect_filled(Rect::from_center_size(c + vec2(dx, 0.0), vec2(3.5, 11.0)), 1.0, Color32::WHITE); }
                    } else {
                        p.add(egui::Shape::convex_polygon(vec![c + vec2(-3.5, -6.0), c + vec2(6.5, 0.0), c + vec2(-3.5, 6.0)], Color32::WHITE, Stroke::NONE));
                    }
                    clicked = resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(if me.is_some() { "Stop" } else { "Play" }).clicked();
                    let time = match (me.is_some(), len > 0.0) {
                        (true, true) => format!("{} / {}", fmt_secs(pos), fmt_secs(len)),
                        (true, false) => "Loading…".to_owned(),
                        _ => String::new(),
                    };
                    // the bar: click or drag anywhere on it to play from there
                    let (bar, resp) = ui.allocate_exact_size(vec2(330.0, 20.0), Sense::click_and_drag());
                    let at = resp.interact_pointer_pos().map(|p| ((p.x - bar.left()) / bar.width()).clamp(0.0, 1.0));
                    let shown = match at { Some(f) if resp.dragged() => f, _ if len > 0.0 => (pos / len).min(1.0), _ => 0.0 };
                    let track = Rect::from_center_size(bar.center(), vec2(bar.width(), 6.0));
                    let p = ui.painter();
                    p.rect_filled(track, 3.0, CARD_EDGE);
                    p.rect_filled(Rect::from_min_size(track.min, vec2(track.width() * shown, 6.0)), 3.0, ACCENT);
                    if me.is_some() || resp.hovered() { p.circle_filled(egui::pos2(track.left() + track.width() * shown, track.center().y), 7.0, Color32::WHITE); }
                    if resp.clicked() || resp.drag_stopped() || (resp.dragged() && me.is_some()) { seek = at; }
                    resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                    ui.label(RichText::new(time).small().color(MUTED));
                });
            }));
            if let Some(f) = seek { return Some(Action::Seek(url.clone(), f)); }
            if clicked { return Some(Action::Voice(url.clone())); }
        }
        Media::Embed { site, author, title, url, desc, color, thumb, big } => { // link preview card with a coloured edge, laid out like Discord's
            let edge = color.map_or(Color32::from_rgb(0x4c, 0x4c, 0x54), |c| Color32::from_rgb((c >> 16) as u8, (c >> 8) as u8, c as u8));
            let mut act = None;
            let card = Frame::new().fill(INPUT).corner_radius(4).inner_margin(Margin { left: 16, right: 16, top: 10, bottom: 14 }).show(ui, |ui| {
                ui.set_max_width(400.0);
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui.set_max_width(if thumb.is_empty() { 400.0 } else { 304.0 });
                        if !site.is_empty() { ui.label(RichText::new(site).size(12.0).color(MUTED)); }
                        if !author.is_empty() { rich_text(ui, author, 14.0, true, |t| RichText::new(t).strong().size(14.0).color(TEXT)); }
                        if !title.is_empty() {
                            let t = RichText::new(title).strong().size(16.0).color(LINK);
                            if url.is_empty() { ui.label(t); } else { ui.hyperlink_to(t, url).on_hover_text(url); }
                        }
                        if !desc.is_empty() {
                            let mut short: String = desc.chars().take(300).collect();
                            if short.len() < desc.len() { short.push('…'); }
                            rich_text(ui, &short, 14.0, true, |t| RichText::new(t).size(14.0).color(CHANNEL));
                        }
                    });
                    if !thumb.is_empty() { ui.add_space(16.0); ui.add(egui::Image::new(thumb.as_str()).fit_to_exact_size(Vec2::splat(80.0)).corner_radius(4)); }
                });
                if let Some(b) = big { ui.add_space(10.0); act = media_ui(ui, b, playing, video, vid_vol, vid_drag, vid_drag_now); }
            });
            let r = card.response.rect;
            ui.painter().rect_filled(Rect::from_min_size(r.min, vec2(4.0, r.height())), CornerRadius { nw: 4, sw: 4, ne: 0, se: 0 }, edge);
            if act.is_some() { return act; }
        }
    }
    None
}

/// "28 November 2026" centred on a line across the chat.
fn date_divider(ui: &mut egui::Ui, day: chrono::NaiveDate) {
    ui.add_space(14.0);
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 14.0), Sense::hover());
    let text = day.format("%-d %B %Y").to_string();
    let p = ui.painter();
    let label = p.layout_no_wrap(text, FontId::proportional(12.0), MUTED);
    let gap = label.size().x / 2.0 + 8.0;
    p.hline(r.left()..=r.center().x - gap, r.center().y, Stroke::new(1.0, LINE));
    p.hline(r.center().x + gap..=r.right(), r.center().y, Stroke::new(1.0, LINE));
    p.galley(r.center() - label.size() / 2.0, label, MUTED);
}

/// A 32×32 icon button like Discord's toolbar ones: grey glyph, a soft square on hover; `off` draws it red and struck through (muted).
/// The rail's "+" under the servers (Discord's Add a Server): a green plus that fills in on hover.
fn add_server_button(ui: &mut egui::Ui) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::click());
    let hot = glow(ui, resp.id, resp.hovered());
    let (fill, fg) = (INPUT.lerp_to_gamma(ONLINE, hot), ONLINE.lerp_to_gamma(Color32::WHITE, hot));
    ui.painter().rect_filled(rect, 12, fill);
    let c = rect.center();
    for d in [vec2(7.0, 0.0), vec2(0.0, 7.0)] { ui.painter().line_segment([c - d, c + d], Stroke::new(2.2, fg)); }
    resp.on_hover_text("Join a Server")
}

/// The phone layout's back arrow (a chevron, drawn: the fonts have none that looks right), a finger-sized target.
fn back_button(ui: &mut egui::Ui) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::click());
    let c = rect.center();
    let color = if resp.is_pointer_button_down_on() { MUTED } else { TEXT };
    ui.painter().line(vec![c + vec2(4.0, -8.0), c + vec2(-4.0, 0.0), c + vec2(4.0, 8.0)], Stroke::new(2.4, color));
    resp
}

fn icon_button(ui: &mut egui::Ui, glyph: &str, off: bool, tip: &str) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
    let p = ui.painter();
    let hot = glow(ui, resp.id, resp.hovered());
    p.rect_filled(rect, 6.0, SELECTED.gamma_multiply(hot));
    let color = if off { DELETED } else { CHANNEL.lerp_to_gamma(TEXT, hot) };
    match glyph {
        "mic" | "headset" => voice_glyph(p, rect.center(), 1.0, glyph, color),
        _ => { p.text(rect.center(), Align2::CENTER_CENTER, glyph, FontId::proportional(18.0), color); }
    }
    if off { p.line_segment([rect.left_top() + vec2(8.0, 8.0), rect.right_bottom() - vec2(8.0, 8.0)], Stroke::new(2.0, DELETED)); }
    resp.on_hover_text(tip)
}

/// Discord's mic or headset, drawn (the emoji font's look nothing like them), centred on `c`; `k` scales it (1: ~18 px).
fn voice_glyph(p: &egui::Painter, c: egui::Pos2, k: f32, glyph: &str, color: Color32) {
    let s = Stroke::new(2.0 * k.max(0.6), color);
    let arc = |r: f32, from: f32, to: f32, at: egui::Pos2| (0..=12).map(|i| { let a = from + (to - from) * i as f32 / 12.0; at + vec2(a.cos(), a.sin()) * r * k }).collect::<Vec<_>>();
    if glyph == "mic" {
        p.rect_filled(Rect::from_center_size(c + vec2(0.0, -3.0) * k, vec2(6.0, 11.0) * k), 3.0 * k, color);
        p.line(arc(6.0, 0.0, std::f32::consts::PI, c + vec2(0.0, -1.0) * k), s); // the cradle
        p.line_segment([c + vec2(0.0, 5.0) * k, c + vec2(0.0, 8.0) * k], s);
    } else {
        p.line(arc(7.0, std::f32::consts::PI, std::f32::consts::TAU, c + vec2(0.0, 1.0) * k), s); // the band
        for dx in [-6.0, 6.0] { p.rect_filled(Rect::from_center_size(c + vec2(dx, 4.0) * k, vec2(4.0, 7.0) * k), 1.5 * k, color); }
    }
}

/// The largest rectangle of `size`'s shape that fits in `area`, centred.
fn fit_in(size: Vec2, area: Rect) -> Rect {
    let k = (area.width() / size.x.max(1.0)).min(area.height() / size.y.max(1.0)).max(0.0);
    Rect::from_center_size(area.center(), size * k)
}

const TILE_NAME: f32 = 22.0; // room for the name under each camera picture

/// Where each camera picture goes in `area`: in as many columns as show them largest, a short last row centred.
fn tile_grid(area: Rect, sizes: &[Vec2]) -> Vec<Rect> {
    const GAP: f32 = 10.0;
    let n = sizes.len();
    let layout = |cols: usize| -> Vec<Rect> {
        let cell = (area.size() + Vec2::splat(GAP)) / vec2(cols as f32, n.div_ceil(cols) as f32);
        sizes.iter().enumerate().map(|(i, &size)| {
            let (row, col) = (i / cols, i % cols);
            let short = cols - cols.min(n - row * cols); // empty places in this row
            let at = area.min + cell * vec2(col as f32 + short as f32 / 2.0, row as f32);
            fit_in(size, Rect::from_min_size(at, (cell - vec2(GAP, GAP + TILE_NAME)).max(Vec2::ZERO)))
        }).collect()
    };
    let shown = |l: &Vec<Rect>| l.iter().map(|r| r.area()).sum::<f32>();
    (1..=n).map(layout).max_by(|a, b| shown(a).total_cmp(&shown(b))).unwrap_or_default()
}

/// Deafened (a slashed headset) or muted (a slashed mic), red as in Discord, after a name; nothing otherwise.
fn voice_icons(ui: &mut egui::Ui, flags: discord::VoiceFlags) {
    let (glyph, tip) = match (flags.deaf, flags.muted) { (true, _) => ("headset", "Deafened"), (_, true) => ("mic", "Muted"), _ => return };
    let (r, resp) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
    slashed_glyph(ui.painter(), r.center(), glyph);
    resp.on_hover_text(tip);
}

/// A red mic or headset with a line through it, 16 px.
fn slashed_glyph(p: &egui::Painter, c: egui::Pos2, glyph: &str) {
    voice_glyph(p, c, 0.55, glyph, DELETED);
    p.line_segment([c - Vec2::splat(6.0), c + Vec2::splat(6.0)], Stroke::new(1.5, DELETED));
}

/// Someone in the call, as the game overlay shows them.
#[cfg(windows)]
struct OverlayRow { name: String, pic: String, flags: discord::VoiceFlags, talking: bool }

#[cfg(windows)]
const OVERLAY_TITLE: &str = "Dancord overlay"; // never seen: how `place_overlay` finds the window

/// The overlay's window: only as big as its card can get, so there's little for Windows to blend over the game.
#[cfg(windows)]
fn overlay_window(shown: usize, total: usize) -> egui::ViewportBuilder {
    egui::ViewportBuilder::default().with_title(OVERLAY_TITLE).with_decorations(false).with_transparent(true)
        .with_always_on_top().with_mouse_passthrough(true).with_taskbar(false).with_active(false).with_resizable(false)
        .with_inner_size(vec2(300.0, 38.0 + 34.0 * shown as f32 + if total > shown { 20.0 } else { 0.0 }))
}

/// The place `at` (0-8: rows of three, top left to bottom right) in `room` for something of `size`.
#[cfg(windows)]
fn spot(at: u8, room: Rect, size: Vec2) -> Rect {
    Rect::from_min_size(room.min + (room.size() - size) * vec2((at % 3) as f32, (at / 3) as f32) / 2.0, size)
}

/// The game overlay's card: the channel and how many are in it, then everyone, as wide as the longest name needs. Nothing
/// moves in it, so it's only redrawn when something changed. `at`: which side of its window it keeps to.
#[cfg(windows)]
fn overlay_card(ui: &egui::Ui, title: &str, people: &[OverlayRow], total: usize, at: u8) {
    let (p, full) = (ui.painter(), ui.max_rect());
    let text = |t: &str, size: f32, color: Color32, max: f32| {
        let mut job = egui::text::LayoutJob::simple_singleline(t.to_owned(), FontId::proportional(size), color);
        job.wrap = egui::text::TextWrapping::truncate_at_width(max);
        p.layout_job(job)
    };
    let title = text(title, 12.0, MUTED, 200.0);
    let count = text(&total.to_string(), 12.0, MUTED, 40.0);
    let rows: Vec<_> = people.iter().map(|o| {
        let f = o.flags;
        let icons = 20.0 * (u8::from(f.deaf) + u8::from(f.muted) + u8::from(f.video)) as f32 + if f.streaming { 36.0 } else { 0.0 };
        (o, text(&o.name, 14.0, if o.talking { Color32::WHITE } else { Color32::from_gray(0xd0) }, 150.0), icons)
    }).collect();
    let w = rows.iter().map(|(_, name, icons)| 60.0 + name.size().x + icons).fold(title.size().x + count.size().x + 36.0, f32::max).min(full.width());
    let card = spot(at % 3, full, vec2(w, full.height()));
    p.rect_filled(card, 12.0, Color32::from_rgba_unmultiplied(0x14, 0x15, 0x18, 210));
    let y = card.top() + 17.0;
    let end = card.right() - 12.0 - count.size().x;
    p.galley(egui::pos2(card.left() + 12.0, y - title.size().y / 2.0), title, MUTED);
    p.galley(egui::pos2(end, y - count.size().y / 2.0), count, MUTED);
    for (i, (o, name, icons)) in rows.into_iter().enumerate() {
        let row = Rect::from_min_size(card.min + vec2(4.0, 32.0 + 34.0 * i as f32), vec2(w - 8.0, 32.0));
        if o.talking { p.rect_filled(row, 9.0, ONLINE.gamma_multiply(0.25)); }
        let face = Rect::from_center_size(row.left_center() + vec2(20.0, 0.0), Vec2::splat(24.0));
        paint_avatar(ui, face, &o.name, &o.pic, None, Color32::TRANSPARENT);
        if o.talking { p.circle_stroke(face.center(), 13.5, Stroke::new(2.0, Color32::from_rgb(0x3b, 0xd1, 0x6f))); }
        p.galley(egui::pos2(face.right() + 10.0, row.center().y - name.size().y / 2.0), name, TEXT);
        let mut at = egui::pos2(row.right() - 8.0 - icons, row.center().y); // the icons line up on the right
        if o.flags.streaming { live_badge(ui, at + vec2(21.0, 0.0)); at.x += 36.0; }
        if o.flags.video { // a little camera
            let c = at + vec2(12.0, 0.0);
            p.rect_filled(Rect::from_center_size(c - vec2(2.0, 0.0), vec2(9.0, 8.0)), 2.0, CHANNEL);
            p.add(egui::Shape::convex_polygon(vec![c + vec2(3.5, 0.0), c + vec2(7.0, -3.5), c + vec2(7.0, 3.5)], CHANNEL, Stroke::NONE));
            at.x += 20.0;
        }
        for (on, glyph) in [(o.flags.muted, "mic"), (o.flags.deaf, "headset")] {
            if on { slashed_glyph(p, at + vec2(12.0, 0.0), glyph); at.x += 20.0; }
        }
    }
    if total > people.len() {
        p.text(egui::pos2(card.left() + 12.0, card.bottom() - 13.0), Align2::LEFT_CENTER, format!("+{} more", total - people.len()), FontId::proportional(12.0), MUTED);
    }
}

/// Puts the overlay's window at its place on the game's screen, in pixels (so whatever the screen's scale or our zoom), and
/// cuts it down to what we draw: otherwise Windows puts a shadow round it, and a line along the top row of pixels.
#[cfg(windows)]
fn place_overlay(screen: [i32; 4], at: u8) {
    use windows::Win32::Graphics::Gdi::{CreateRectRgn, GetWindowRgnBox, SetWindowRgn};
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowRect, GetWindowThreadProcessId, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos};
    let title: Vec<u16> = OVERLAY_TITLE.encode_utf16().chain([0]).collect();
    unsafe {
        let Ok(w) = FindWindowW(None, windows::core::PCWSTR(title.as_ptr())) else { return };
        let mut pid = 0u32;
        GetWindowThreadProcessId(w, Some(&mut pid));
        let mut r = Default::default();
        if pid != std::process::id() || GetWindowRect(w, &mut r).is_err() { return; }
        let (width, height) = (r.right - r.left, r.bottom - r.top);
        let mut cut = Default::default();
        GetWindowRgnBox(w, &mut cut);
        if (cut.top, cut.right, cut.bottom) != (1, width, height) { SetWindowRgn(w, Some(CreateRectRgn(0, 1, width, height)), true); } // Windows owns the region now
        let [left, top, right, bottom] = screen.map(|n| n as f32);
        let room = Rect::from_min_max(egui::pos2(left, top), egui::pos2(right, bottom)).shrink(16.0);
        let to = spot(at, room, vec2(width as f32, height as f32)).min.round();
        if (r.left, r.top) != (to.x as i32, to.y as i32) {
            let _ = SetWindowPos(w, None, to.x as i32, to.y as i32, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }
}

/// Picks where the game overlay goes: a little screen with a place to click at each corner and side.
#[cfg(windows)]
fn overlay_spot(ui: &mut egui::Ui, at: &mut u8) {
    const NAMES: [&str; 9] = ["Top left", "Top", "Top right", "Left", "", "Right", "Bottom left", "Bottom", "Bottom right"];
    field_label(ui, &format!("OVERLAY POSITION: {}", NAMES[*at as usize].to_uppercase()));
    ui.add_space(4.0);
    let (screen, _) = ui.allocate_exact_size(vec2(208.0, 117.0), Sense::hover());
    ui.painter().rect(screen, 8.0, RAIL, Stroke::new(1.0, CARD_EDGE), egui::StrokeKind::Inside);
    for (i, name) in (0u8..).zip(NAMES).filter(|(i, _)| *i != 4) { // not the middle: that's where you're aiming
        let r = spot(i, screen.shrink(8.0), vec2(56.0, 28.0));
        let resp = ui.interact(r, egui::Id::unique(("overlay-spot", i)), Sense::click()).on_hover_text(name).on_hover_cursor(egui::CursorIcon::PointingHand);
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, *at == i, name));
        ui.painter().rect_filled(r, 5.0, if *at == i { ACCENT } else if resp.hovered() || resp.has_focus() { SELECTED } else { INPUT });
        if resp.clicked() { *at = i; }
    }
}

/// A pasted picture, saved as a PNG in the temp folder for uploading.
fn pasted_png(img: &egui::ColorImage) -> Option<PathBuf> {
    use image::ImageEncoder;
    // shortcut: the file stays in %TEMP% for Windows to clean up; delete it after the upload if that ever matters
    // (milliseconds in the name: two pastes in one second are two files, not one overwriting the other)
    let path = std::env::temp_dir().join(format!("pasted-{}.png", chrono::Local::now().format("%Y%m%d-%H%M%S%3f")));
    let [w, h] = img.size;
    let rgba: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_srgba_unmultiplied()).collect();
    let file = std::io::BufWriter::new(std::fs::File::create(&path).ok()?);
    // fast compression: a big screenshot otherwise stalls the window for a noticeable moment
    image::codecs::png::PngEncoder::new_with_quality(file, image::codecs::png::CompressionType::Fast, image::codecs::png::FilterType::Adaptive)
        .write_image(&rgba, w as u32, h as u32, image::ExtendedColorType::Rgba8).ok()?;
    Some(path)
}

/// Pictures small enough to preview on their card before they're sent.
fn previewable(p: &Path) -> bool {
    let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp") && std::fs::metadata(p).is_ok_and(|m| m.len() < 25_000_000)
}

/// egui's default texture cache keeps every image ever shown, plus its downloaded bytes and decoded pixels, forever:
/// hours of scrolling chats and GIFs grew Dancord past 2 GB. This one keeps only the GPU texture, and drops it
/// (and any animation's frames) once the image hasn't been drawn for a minute; showing it again re-fetches it.
#[derive(Default)]
struct ImageCache(egui::mutex::Mutex<HashMap<(String, egui::TextureOptions), (egui::load::SizedTexture, egui::TextureHandle, std::time::Instant)>>);

impl ImageCache {
    const KEEP: Duration = Duration::from_secs(60);

    /// Drops textures not drawn for KEEP. Not in `end_pass`: egui calls that with the Context locked.
    fn evict(&self, ctx: &egui::Context) {
        let mut cache = self.0.lock();
        let mut gone: Vec<String> = Vec::new();
        cache.retain(|(u, _), (_, _, used)| used.elapsed() < Self::KEEP || { gone.push(u.clone()); false });
        // an animation is downloaded and decoded once for all its frames: free that when none of its frames is left
        let bases: HashSet<&str> = gone.iter().map(|u| animation_base(u)).collect();
        let free: Vec<&str> = bases.into_iter().filter(|b| cache.keys().all(|(u, _)| animation_base(u) != *b)).collect();
        drop(cache);
        for b in free { forget_source(ctx, b); }
    }
}

/// The whole image an animation frame's URI ("url#3") belongs to.
fn animation_base(uri: &str) -> &str {
    egui::decode_animated_image_uri(uri).map_or(uri, |(base, _)| base)
}

/// Forgets a URI's downloaded bytes and decoded pixels (not its texture).
fn forget_source(ctx: &egui::Context, uri: &str) {
    let loaders = ctx.loaders();
    egui::load::BytesLoader::forget(&*loaders.include, uri);
    for l in loaders.bytes.lock().iter() { l.forget(uri); }
    for l in loaders.image.lock().iter() { l.forget(uri); }
}

impl egui::load::TextureLoader for ImageCache {
    fn id(&self) -> &str { "dancord::ImageCache" }

    fn load(&self, ctx: &egui::Context, uri: &str, options: egui::TextureOptions, size: egui::SizeHint) -> egui::load::TextureLoadResult {
        let key = (uri.to_owned(), options);
        if let Some((tex, _, used)) = self.0.lock().get_mut(&key) {
            *used = std::time::Instant::now();
            return Ok(egui::load::TexturePoll::Ready { texture: *tex });
        }
        match ctx.try_load_image(uri, size)? {
            egui::load::ImagePoll::Pending { size } => Ok(egui::load::TexturePoll::Pending { size }),
            egui::load::ImagePoll::Ready { image } => {
                let source_size = image.source_size;
                let handle = ctx.load_texture(uri, image, options);
                let tex = egui::load::SizedTexture::new(handle.id(), source_size);
                self.0.lock().insert(key, (tex, handle, std::time::Instant::now()));
                if animation_base(uri) == uri { forget_source(ctx, uri); } // still frames' bytes and pixels are now on the GPU
                Ok(egui::load::TexturePoll::Ready { texture: tex })
            }
        }
    }

    fn forget(&self, uri: &str) { self.0.lock().retain(|(u, _), _| u != uri); }

    fn forget_all(&self) { self.0.lock().clear(); }

    fn byte_size(&self) -> usize { self.0.lock().values().map(|(_, h, _)| h.byte_size()).sum() }
}

/// Downloads pictures, a few at a time over connections that stay open.
struct HttpImages {
    cache: Arc<egui::mutex::Mutex<HashMap<String, Download>>>,
    jobs: Sender<(String, egui::Context)>,
}

type Download = std::task::Poll<Result<(Arc<[u8]>, Option<String>), String>>; // bytes and MIME type, or why it failed

impl HttpImages {
    fn new() -> Self {
        let (jobs, rx) = channel::<(String, egui::Context)>();
        let (cache, rx) = (Arc::new(egui::mutex::Mutex::new(HashMap::<String, Download>::new())), Arc::new(std::sync::Mutex::new(rx)));
        for _ in 0..8 {
            let (cache, rx) = (cache.clone(), rx.clone());
            std::thread::spawn(move || loop {
                let Ok((uri, ctx)) = rx.lock().unwrap().recv() else { return };
                if !cache.lock().contains_key(&uri) { continue; } // forgotten while it waited
                let got = Self::fetch(&uri).map_err(|e| format!("Couldn't load {uri}: {e}"));
                if let Some(entry) = cache.lock().get_mut(&uri) { *entry = std::task::Poll::Ready(got); }
                ctx.request_repaint(); // with the cache unlocked: egui calls `load` holding its own locks
            });
        }
        HttpImages { cache, jobs }
    }

    fn fetch(uri: &str) -> Result<(Arc<[u8]>, Option<String>), ureq::Error> {
        let mut r = discord::http().get(uri).call()?;
        let mime = r.headers().get("content-type").and_then(|v| v.to_str().ok()).map(str::to_owned);
        Ok((r.body_mut().with_config().limit(512 << 20).read_to_vec()?.into(), mime))
    }
}

impl egui::load::BytesLoader for HttpImages {
    fn id(&self) -> &str { "dancord::HttpImages" }

    fn load(&self, ctx: &egui::Context, uri: &str) -> egui::load::BytesLoadResult {
        use egui::load::{BytesPoll, LoadError};
        if !uri.starts_with("https://") && !uri.starts_with("http://") { return Err(LoadError::NotSupported); }
        let mut cache = self.cache.lock();
        match cache.get(uri) {
            Some(std::task::Poll::Ready(Ok((bytes, mime)))) => Ok(BytesPoll::Ready { size: None, bytes: egui::load::Bytes::Shared(bytes.clone()), mime: mime.clone() }),
            Some(std::task::Poll::Ready(Err(e))) => Err(LoadError::Loading(e.clone())),
            Some(std::task::Poll::Pending) => Ok(BytesPoll::Pending { size: None }),
            None => {
                cache.insert(uri.to_owned(), std::task::Poll::Pending);
                let _ = self.jobs.send((uri.to_owned(), ctx.clone()));
                Ok(BytesPoll::Pending { size: None })
            }
        }
    }

    fn forget(&self, uri: &str) { self.cache.lock().remove(uri); }

    fn forget_all(&self) { self.cache.lock().clear(); }

    fn byte_size(&self) -> usize {
        self.cache.lock().values().map(|d| if let std::task::Poll::Ready(Ok((b, _))) = d { b.len() } else { 0 }).sum()
    }

    fn has_pending(&self) -> bool { self.cache.lock().values().any(|d| d.is_pending()) }
}

/// "Uploading · 3.4 MB of 12.0 MB · about 20 s left", over a bar that fills as it goes.
fn upload_bar(ui: &mut egui::Ui, u: &discord::Upload) {
    let sent = u.sent.load(Ordering::Relaxed).min(u.total);
    let frac = if u.total > 0 { sent as f32 / u.total as f32 } else { 0.0 };
    let left = time_left(sent, u.total, u.started.elapsed()).map_or("working out time left…".to_owned(), |s| format!("about {} left", fmt_secs(s)));
    let text = if sent >= u.total { "Sending message…".to_owned() } else { format!("Uploading · {} of {} ({:.0}%) · {left}", fmt_size(sent), fmt_size(u.total), frac * 100.0) };
    ui.label(RichText::new(text).size(13.0).color(CHANNEL));
    let frac = ui.ctx().animate_value_with_time(egui::Id::unique(("upload", u.started)), frac, ui.style().animation_time);
    ui.add(egui::ProgressBar::new(frac).desired_height(6.0).fill(ACCENT));
    ui.add_space(6.0);
}

/// Seconds an upload still needs at the speed it has averaged so far; None until there's enough to tell.
fn time_left(sent: u64, total: u64, elapsed: Duration) -> Option<f32> {
    let secs = elapsed.as_secs_f32();
    (sent > 0 && secs >= 1.0).then(|| (total.saturating_sub(sent)) as f32 / (sent as f32 / secs))
}

/// The screen (left, top, right, bottom in pixels) that the window in front fills, when it's another program's:
/// a game in fullscreen or borderless fullscreen. Not the desktop or taskbar, and not Dancord itself.
#[cfg(windows)]
fn fullscreen_game() -> Option<[i32; 4]> {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
    use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId};
    unsafe {
        let w = GetForegroundWindow();
        if w.is_invalid() { return None; }
        let mut pid = 0u32;
        GetWindowThreadProcessId(w, Some(&mut pid));
        if pid == std::process::id() { return None; }
        let mut class = [0u16; 64];
        let n = GetClassNameW(w, &mut class).max(0) as usize;
        if matches!(String::from_utf16_lossy(&class[..n]).as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd") { return None; }
        let mut r = Default::default();
        GetWindowRect(w, &mut r).ok()?;
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() { return None; }
        let m = mi.rcMonitor;
        (r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom).then_some([m.left, m.top, m.right, m.bottom])
    }
}

/// Where a waiting file's preview lives in egui's image cache (ends in the file's name, so its format is known).
fn staged_uri(p: &Path) -> String { format!("bytes://staged/{}", p.display()) }

/// A small gold crown by the owner's name (painted, so it doesn't depend on the font having 👑).
fn crown(ui: &mut egui::Ui, tip: &str) {
    let (r, resp) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
    let (l, t, w, h) = (r.left() + 1.0, r.top() + 3.0, 12.0, 8.0);
    let gold = Color32::from_rgb(0xF0, 0xB2, 0x32);
    let base = t + h * 0.55;
    ui.painter().rect_filled(Rect::from_min_max(egui::pos2(l, base), egui::pos2(l + w, t + h)), 1.0, gold); // the band
    for spike in [[egui::pos2(l, t), egui::pos2(l, base), egui::pos2(l + w * 0.4, base)], // three points (each convex on its own)
        [egui::pos2(l + w * 0.5, t - 1.0), egui::pos2(l + w * 0.25, base), egui::pos2(l + w * 0.75, base)],
        [egui::pos2(l + w, t), egui::pos2(l + w * 0.6, base), egui::pos2(l + w, base)]] {
        ui.painter().add(egui::Shape::convex_polygon(spike.to_vec(), gold, Stroke::NONE));
    }
    resp.on_hover_text(tip);
}

/// The same, as a badge on the bottom-right of an avatar (`rect`), ringed in the background colour.
fn voice_badge(ui: &egui::Ui, rect: Rect, flags: discord::VoiceFlags, ring: Color32) {
    let glyph = match (flags.deaf, flags.muted) { (true, _) => "headset", (_, true) => "mic", _ => return };
    let c = rect.right_bottom() - vec2(4.0, 4.0);
    ui.painter().circle_filled(c, 8.5, ring);
    ui.painter().circle_filled(c, 7.0, Color32::from_rgb(0x23, 0x24, 0x28));
    voice_glyph(ui.painter(), c, 0.4, glyph, DELETED);
    ui.painter().line_segment([c + vec2(-4.0, -4.0), c + vec2(4.0, 4.0)], Stroke::new(1.3, DELETED));
}

/// Discord's red mention count, centred on `at`, ringed in the background colour so it stands off the icon. It pops up, and
/// shrinks away once `n` is 0. `id`: whose it is.
fn mention_badge(ui: &egui::Ui, id: egui::Id, at: egui::Pos2, n: u32, ring: Color32) {
    let size = spring(ui.ctx(), id.with("badge"), f32::from(n > 0), if n > 0 { BOUNCY } else { (0.2, 1.0) });
    if size <= 0.01 { return; }
    let from = ui.painter().add(egui::Shape::Noop);
    let text = match n { 0 => String::new(), 1..=99 => n.to_string(), _ => "99+".to_owned() };
    let p = ui.painter();
    let label = p.layout_no_wrap(text, FontId::proportional(11.0), Color32::WHITE);
    let r = Rect::from_center_size(at, vec2((label.size().x + 9.0).max(16.0), 16.0));
    p.rect_filled(r.expand(3.0), 11.0, ring);
    p.rect_filled(r, 8.0, DELETED);
    p.galley(r.center() - label.size() / 2.0, label, Color32::WHITE);
    shift(ui, from, scaled(at, size));
}

/// Server icon (or initials) as a rounded square, with the pill marking the open server.
fn guild_icon(ui: &mut egui::Ui, g: &Guild, selected: bool, unread: bool, pings: u32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::click());
    const RADIUS: u8 = 12; // Discord's rounded squares
    let pic = egui::Image::new(g.icon.as_str()).corner_radius(RADIUS);
    let p = ui.painter();
    let t = faded(ui, &pic, &g.icon, rect.size());
    if t < 1.0 {
        let fill = INPUT.lerp_to_gamma(ACCENT, glow(ui, resp.id, selected || resp.hovered()));
        p.rect_filled(rect, RADIUS, fill.gamma_multiply(1.0 - t));
        p.text(rect.center(), Align2::CENTER_CENTER, initials(&g.name), FontId::proportional(15.0), TEXT.gamma_multiply(1.0 - t));
    }
    if t > 0.0 { pic.tint(Color32::WHITE.gamma_multiply(t)).paint_at(ui, rect); }
    // the white pill on the rail's left edge: tall when open, half on hover, a dot for unread messages
    let pill = spring(ui.ctx(), egui::Id::unique(("pill", &g.id)), if selected { 40.0 } else if resp.hovered() { 20.0 } else if unread { 8.0 } else { 0.0 }, SNAPPY);
    if pill > 1.0 {
        p.rect_filled(Rect::from_center_size(egui::pos2(rect.left() - 20.0, rect.center().y), vec2(8.0, pill)), 4.0, Color32::WHITE);
    }
    mention_badge(ui, egui::Id::unique(("server", &g.id)), rect.right_bottom() - vec2(4.0, 4.0), pings, RAIL);
    resp.on_hover_text(&g.name)
}

/// A category's header in a server's channel list: a chevron (pointing right when folded) and the name in capitals.
/// `key`: which category that is, among all servers'.
fn category_row(ui: &mut egui::Ui, key: &str, name: &str, shut: bool) -> egui::Response {
    ui.add_space(12.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 18.0), Sense::click());
    let id = egui::Id::unique(("category", key));
    let color = MUTED.lerp_to_gamma(TEXT, glow(ui, id, resp.hovered()));
    let c = egui::pos2(rect.left() + 8.0, rect.center().y);
    let turn = egui::emath::Rot2::from_angle(spring(ui.ctx(), id, f32::from(!shut), SNAPPY) * std::f32::consts::FRAC_PI_2);
    ui.painter().line([vec2(-1.5, -3.5), vec2(2.0, 0.0), vec2(-1.5, 3.5)].map(|v| c + turn * v).to_vec(), Stroke::new(1.6, color));
    ui.painter().text(egui::pos2(rect.left() + 16.0, rect.center().y), Align2::LEFT_CENTER, name.to_uppercase(), FontId::proportional(12.0), color);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Leaves a list row's space empty when it's scrolled out of view: true if it was.
fn skip_row(ui: &mut egui::Ui, height: f32) -> bool {
    let hidden = !ui.is_rect_visible(Rect::from_min_size(ui.cursor().min, vec2(1.0, height)));
    if hidden { ui.add_space(height + ui.spacing().item_spacing.y); }
    hidden
}

fn channel_row_height(dm: bool) -> f32 { if dm { 44.0 } else { 34.0 } }

/// Channel list row. DMs get the person's picture with their status (or the group's icon).
/// `unread`: new messages since you last looked (bold, white); `pings`: DMs and @mentions waiting (red badge).
/// `call`: (people in its call, anyone streaming) shown at the right.
/// `sub`: a second, smaller line under DM names ("4 Members", "In a call", "Playing …").
fn channel_row(ui: &mut egui::Ui, c: &discord::Channel, dm: bool, status: Option<&str>, selected: bool, call: Option<(usize, bool)>,
    sub: Option<(String, Color32)>, unread: bool, pings: u32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), channel_row_height(dm)), Sense::click());
    let (fill, lit) = row_glow(ui, egui::Id::unique(("channel-row", &c.id)), SIDEBAR, selected, resp.hovered());
    ui.painter().rect_filled(rect, 6.0, fill);
    let mut text_left = rect.left() + 10.0;
    if dm {
        let a = Rect::from_center_size(egui::pos2(rect.left() + 24.0, rect.center().y), Vec2::splat(32.0));
        paint_avatar(ui, a, &c.name, &c.icon, status, fill);
        text_left = a.right() + 10.0;
    }
    let color = if unread { TEXT } else { CHANNEL.lerp_to_gamma(TEXT, lit) }; // unread: white and bold, as in Discord
    let mut right = rect.right() - 6.0;
    mention_badge(ui, egui::Id::unique(("channel", &c.id)), egui::pos2(right - 10.0, rect.center().y), pings, fill);
    if pings > 0 { right -= 28.0; }
    if let Some((n, live)) = call {
        let p = ui.painter();
        p.text(egui::pos2(right, rect.center().y), Align2::RIGHT_CENTER, format!("🔊 {n}"), FontId::proportional(12.0), ONLINE);
        right -= 34.0;
        if live { live_badge(ui, egui::pos2(right - 12.0, rect.center().y)); right -= 32.0; }
    }
    // the text block, centred vertically; a detached child so it can't move the list's layout or widen the panel
    let h = if sub.is_some() { 38.0 } else { 22.0 };
    let text_rect = Rect::from_min_max(egui::pos2(text_left, rect.center().y - h / 2.0), egui::pos2(right, rect.center().y + h / 2.0));
    let mut child = ui.new_child(UiBuilder::new().max_rect(text_rect).layout(egui::Layout::top_down(egui::Align::Min)));
    child.set_clip_rect(text_rect.expand2(vec2(0.0, 4.0)).intersect(ui.clip_rect())); // cut off long names; stay inside the scrolled list
    child.spacing_mut().item_spacing.y = 0.0;
    rich_text(&mut child, &c.name, 16.0, false, |t| { let r = RichText::new(t).size(16.0).color(color); if unread && !selected { r.strong() } else { r } }); // server channels already carry "# "
    if let Some((text, col)) = &sub { rich_text(&mut child, text, 12.0, false, |t| RichText::new(t).size(12.0).color(*col)); }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn draw_qr(ui: &mut egui::Ui, width: usize, dark: &[bool]) {
    let n = width + 4; // 2-module quiet zone each side
    let cell = (220.0 / n as f32).floor().max(2.0); // whole pixels, no seams between modules
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(cell * n as f32), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 4.0, Color32::WHITE);
    for (i, _) in dark.iter().enumerate().filter(|(_, d)| **d) {
        let pos = rect.min + Vec2::new((i % width + 2) as f32, (i / width + 2) as f32) * cell;
        p.rect_filled(Rect::from_min_size(pos, Vec2::splat(cell)), 0.0, Color32::BLACK);
    }
}

impl eframe::App for App {
    /// See-through where nothing is drawn: only the game overlay leaves gaps (the main window's panels cover it all).
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] { [0.0; 4] }

    /// Touch, before the UI sees it: on Android a finger held still for half a second is a right-click (a long-press
    /// opens the same menus right-clicking does), and lifting it then clicks nothing; and a sideways sweep is
    /// remembered as a swipe for the phone layout to move between its screens.
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        use egui::{Event, PointerButton};
        let mut events = Vec::with_capacity(raw.events.len() + 2);
        for ev in std::mem::take(&mut raw.events) {
            match ev {
                Event::PointerButton { pos, button: PointerButton::Primary, pressed: true, .. } => (self.touch.down, self.touch.moved) = (Some((std::time::Instant::now(), pos)), false),
                Event::PointerMoved(p) if self.touch.down.is_some_and(|(_, at)| at.distance(p) > 12.0) && !self.touch.held => {
                    self.touch.moved = true;
                    if let Some((_, at)) = self.touch.down { // moving: a scroll or a swipe, never a long-press
                        let d = p - at;
                        if d.x.abs() > 80.0 && d.x.abs() > 2.0 * d.y.abs() {
                            self.touch.swipe = Some(d.x);
                            self.touch.down = None; // one swipe per touch, however far the finger goes on
                        }
                    }
                }
                Event::PointerButton { button: PointerButton::Primary, pressed: false, .. } if self.touch.held => {
                    (self.touch.down, self.touch.held) = (None, false);
                    events.push(Event::PointerGone); // the long-press was the click: lifting the finger isn't another one
                    continue;
                }
                Event::PointerButton { button: PointerButton::Primary, pressed: false, .. } => self.touch.down = None,
                _ => {}
            }
            events.push(ev);
        }
        if cfg!(target_os = "android") && let Some((t, pos)) = self.touch.down && !self.touch.held && !self.touch.moved {
            if t.elapsed() > Duration::from_millis(500) {
                self.touch.held = true;
                for pressed in [true, false] { events.push(Event::PointerButton { pos, button: PointerButton::Secondary, pressed, modifiers: Default::default() }); }
            } else {
                ctx.request_repaint_after(Duration::from_millis(50)); // to notice the half second passing with the finger still
            }
        }
        raw.events = events;
    }

    /// Runs even while the window is closed to the tray (`ui` doesn't): Discord's events, ringing, the tray's requests.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(ev) = self.rx.try_recv() { self.handle(ev); }
        self.images.evict(ctx);
        self.uploads.retain(|u| !u.done.load(Ordering::Relaxed));
        #[cfg(windows)]
        self.game_overlay(ctx);
        if self.video.as_ref().is_some_and(|v| v.done.load(Ordering::Relaxed)) {
            self.video = None;
            self.set_video_fullscreen(false);
        }
        if self.playing.as_ref().is_some_and(|p| p.done.load(Ordering::Relaxed)) { self.playing = None; }
        if self.sharing.as_ref().and_then(|s| s.conn.as_ref()).is_some_and(|c| c.stop.load(Ordering::Relaxed)) {
            self.stop_share();
        }
        // ringing: a call coming in, or ours going out with nobody there yet (DM calls)
        let alone = self.joining.as_ref().is_some_and(|(g, c)| g.is_none() && self.in_voice.get(c).is_none_or(|p| p.iter().all(|u| *u == self.me_id)));
        self.sounds.ring(if self.incoming.is_some() { Some(true) } else if alone { Some(false) } else { None });
        let show = |ctx: &egui::Context| {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        };
        // a call is ringing while we sit in the tray: come back to answer it (an open window is left alone: no stolen focus)
        if self.incoming.is_some() && !self.rang && ctx.input(|i| i.viewport().visible()) == Some(false) { show(ctx); }
        self.rang = self.incoming.is_some();
        #[cfg(windows)]
        match tray::take() {
            tray::SHOW => show(ctx),
            tray::QUIT => { self.leave_call(); QUITTING.store(true, Ordering::Relaxed); ctx.send_viewport_cmd(egui::ViewportCommand::Close); }
            _ => {}
        }
        if QUITTING.load(Ordering::Relaxed) {
            self.disconnect_for_exit();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// Runs whenever Dancord actually exits (closing the window, Quit in tray, or updating): leave any active call
    /// and wait briefly for the gateway thread to send VOICE_STATE_UPDATE (channel_id: null) and close cleanly.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        #[cfg(not(target_os = "android"))]
        self.settings.save(settings_path());
        if let Some(v) = self.video.take() { v.done.store(true, Ordering::Relaxed); }
        if let Some(p) = self.playing.take() { p.done.store(true, Ordering::Relaxed); }
        self.disconnect_for_exit();
        self.gw = None; // tells the gateway thread to flush pending commands and close the websocket
        if let Some(done) = self.gw_done.take() {
            let _ = done.recv_timeout(Duration::from_millis(600));
        }
        self.tray = None;
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Ctrl + / Ctrl − zoom too: keep the setting (and slider) in step and remember it
        let z = ui.ctx().zoom_factor();
        if (z - self.settings.zoom).abs() > 0.001 && self.zoom_draft.is_none() {
            self.settings.zoom = z;
            self.settings.save(settings_path());
        }
        #[cfg(not(target_os = "android"))]
        self.track_window(ui.ctx());
        // the open chat counts as read while you can see it
        if let Some(ch) = self.channel.clone().filter(|c| ui.input(|i| i.focused) && !self.more.old_view.contains(c)) { self.unread.remove(&ch); self.mentions.remove(&ch); }
        // the window's X closes to the tray (unless that's turned off, there's no tray, or we're really quitting)
        if ui.ctx().input(|i| i.viewport().close_requested()) && self.settings.close_to_tray && self.tray.is_some() && !QUITTING.load(Ordering::Relaxed) {
            #[cfg(not(target_os = "android"))]
            self.settings.save(settings_path());
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        // a phone's status bar, and its navigation bar or the keyboard: kept clear, in the frame's colour
        let (top, bottom) = system_insets(ui.ctx());
        if top > 0.0 { Panel::top("system-top").exact_size(top).frame(Frame::new().fill(RAIL)).show(ui, |_| {}); }
        if bottom > 0.0 { Panel::bottom("system-bottom").exact_size(bottom).frame(Frame::new().fill(RAIL)).show(ui, |_| {}); }
        self.update_bar(ui);
        if self.token.is_some() { self.main_ui(ui) } else { self.login_ui(ui) }
        // the hand over anything clickable, not just egui's own buttons: rows, avatars, menu items, tabs, chips… (text boxes,
        // resize edges and the like set their own cursor, which is left alone)
        let ctx = ui.ctx();
        let clickable = ctx.viewport(|vp| vp.interact_widgets.hovered.iter().any(|id| vp.prev_pass.widgets.get(*id).is_some_and(|w| w.sense.senses_click())));
        if clickable && ctx.output(|o| o.cursor_icon == egui::CursorIcon::Default) { ctx.set_cursor_icon(egui::CursorIcon::PointingHand); }
    }
}

impl App {
    /// Remembers the desktop window's last visible size, position, and maximized/fullscreen state.
    #[cfg(not(target_os = "android"))]
    fn track_window(&mut self, ctx: &egui::Context) {
        let z = ctx.zoom_factor();
        let (visible, minimized, maximized, fullscreen, inner, outer) = ctx.input(|i| {
            let vp = i.viewport();
            (vp.visible(), vp.minimized, vp.maximized, vp.fullscreen, vp.inner_rect, vp.outer_rect)
        });
        if visible == Some(false) || minimized == Some(true) { return; }
        if let Some(m) = maximized { self.settings.window.maximized = m; }
        // If fullscreen was only entered for the video overlay, keep the underlying window state.
        if let Some(was_fs) = self.video_fullscreen {
            self.settings.window.fullscreen = was_fs;
        } else if let Some(f) = fullscreen {
            self.settings.window.fullscreen = f;
        }
        if !self.settings.window.maximized && !self.settings.window.fullscreen {
            if let Some(r) = inner {
                let (w, h) = (r.width() * z, r.height() * z);
                if w.is_finite() && h.is_finite() && (200.0..=16384.0).contains(&w) && (200.0..=16384.0).contains(&h) {
                    self.settings.window.size = Some([w.round(), h.round()]);
                }
            }
            if let Some(r) = outer {
                let (x, y) = (r.min.x * z, r.min.y * z);
                if x.is_finite() && y.is_finite() && (-10000.0..=10000.0).contains(&x) && (-10000.0..=10000.0).contains(&y) {
                    self.settings.window.pos = Some([x.round(), y.round()]);
                }
            }
        }
    }

    /// "A new version is out": Update now downloads it here, with progress, then installs it and restarts.
    fn update_bar(&mut self, ui: &mut egui::Ui) {
        let downloaded = self.updating.as_ref().map(|p| p.load(Ordering::Relaxed)).filter(|&p| p != update::FAILED);
        let (mut go, mut later) = (false, false);
        let bar = Panel::top("update").frame(Frame::new().fill(ACCENT.linear_multiply(0.3)).inner_margin(Margin::symmetric(16, 8)));
        slide_panel(ui, bar, self.update.is_some(), |ui| { ui.horizontal(|ui| {
            let Some(r) = &self.update else { return };
            match downloaded {
                Some(p) => {
                    ui.label(RichText::new(format!("Downloading Dancord {}…", r.version)).strong().color(TEXT));
                    ui.add(egui::ProgressBar::new(ui.ctx().animate_value_with_time(egui::Id::unique("downloaded"), p as f32 / 100.0, ui.style().animation_time)).desired_width(220.0).show_percentage());
                }
                None => {
                    ui.label(RichText::new(format!("Dancord {} is available (you have {})", r.version, env!("CARGO_PKG_VERSION"))).strong().color(TEXT));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        later = ui.button("Later").clicked();
                        go = ui.add(egui::Button::new(RichText::new("Update now").strong().color(Color32::WHITE)).fill(ACCENT)).clicked();
                    });
                }
            }
        }); });
        if let (true, Some(r)) = (go, &self.update) {
            let p = Arc::new(std::sync::atomic::AtomicU32::new(0));
            update::install(r.clone(), p.clone(), self.tx.clone(), self.ctx.clone());
            self.updating = Some(p);
        }
        if later { self.update = None; }
    }
}

/// Set when Dancord should really exit (Quit in the tray, or the updater handing over to its installer): the window's
/// close then isn't turned into "close to the tray".
pub static QUITTING: AtomicBool = AtomicBool::new(false);

/// The running Android activity, for what only it can tell (what the system bars and keyboard cover).
#[cfg(target_os = "android")]
static ANDROID: std::sync::OnceLock<winit::platform::android::activity::AndroidApp> = std::sync::OnceLock::new();

/// How much of the window's top and bottom (in points) the phone covers: the status bar, and the navigation bar or
/// the on-screen keyboard. Nothing on the desktop.
fn system_insets(ctx: &egui::Context) -> (f32, f32) {
    #[cfg(target_os = "android")]
    if let Some(app) = ANDROID.get() {
        let (r, ppp) = (app.content_rect(), ctx.pixels_per_point()); // the uncovered part, in pixels
        let window = ctx.content_rect().height() * ppp;
        if ctx.egui_wants_keyboard_input() { ctx.request_repaint_after(Duration::from_millis(200)); } // the keyboard slides in after the tap
        if r.bottom > r.top {
            let insets = (r.top as f32 / ppp, (window - r.bottom as f32).max(0.0) / ppp);
            static LAST: std::sync::Mutex<(f32, f32)> = std::sync::Mutex::new((-1.0, -1.0));
            if std::mem::replace(&mut *LAST.lock().unwrap(), insets) != insets { log(&format!("insets: top {} bottom {} (window {window} px)", insets.0, insets.1)); }
            return insets;
        }
    }
    let _ = ctx;
    (0.0, 0.0)
}

/// Android's entry: NativeActivity loads this library and calls here. The same app, laid out for a phone (see
/// `App::mobile`), keeping its files in the app's private storage.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: winit::platform::android::activity::AndroidApp) {
    if let Some(dir) = app.internal_data_path() {
        // SAFETY: the first thing the app does, before any other thread exists to read the environment
        unsafe { std::env::set_var("XDG_CONFIG_HOME", dir); } // data_dir() then is <private storage>/dancord
    }
    log_panics(); // there's no console to see them on a phone
    let _ = ANDROID.set(app.clone());
    let options = eframe::NativeOptions { android_app: Some(app), ..Default::default() };
    if let Err(e) = eframe::run_native("Dancord", options, Box::new(|cc| Ok(Box::new(App::new(cc.egui_ctx.clone()))))) {
        log(&format!("couldn't start: {e}"));
    }
    // the activity is gone (Android closed it): end the process too, so the next start begins afresh; winit can run only
    // one event loop per process, so a second activity in this one would hang
    std::process::exit(0);
}

/// Whether our own VOICE_STATE_UPDATE is left over from the call we switched away from, while `joining` another:
/// a leave before the new channel's state came (`placed` false) or from another server, or one still in the old channel.
fn stale_voice_state(joining: Option<&(Option<String>, String)>, placed: bool, guild: &Option<String>, channel: &Option<String>) -> bool {
    joining.is_some_and(|(g, c)| match channel {
        None => !placed || guild != g,
        Some(ch) => ch != c,
    })
}

/// Writes any panic to dancord.log (what, where, on which thread) before the usual handling, so a crash that closes
/// Dancord leaves its reason behind.
fn log_panics() {
    // once per launch, the log starts afresh past 5 MB (the previous one kept as dancord.old.log): it never shrinks otherwise
    if let Some(dir) = data_dir() && std::fs::metadata(dir.join("dancord.log")).is_ok_and(|m| m.len() > 5 << 20) {
        let _ = std::fs::rename(dir.join("dancord.log"), dir.join("dancord.old.log"));
    }
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |p| {
        log(&format!("panic on thread {:?}: {p}", std::thread::current().name().unwrap_or("?")));
        default(p);
    }));
}

/// The desktop app: one window.
pub fn main() -> eframe::Result {
    log_panics(); // the release build has no console: a crash would otherwise vanish without a trace
    let win = plugins::Settings::load(settings_path()).window;
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Dancord")
        .with_inner_size(win.size.unwrap_or([1100.0, 700.0]))
        .with_icon(egui::IconData { rgba: logo::logo_rgba(64), width: 64, height: 64 });
    if let Some(pos) = win.pos {
        viewport = viewport.with_position(pos);
    }
    if win.fullscreen {
        viewport = viewport.with_fullscreen(true);
    } else if win.maximized {
        viewport = viewport.with_maximized(true);
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native("Dancord", options, Box::new(|cc| Ok(Box::new(App::new(cc.egui_ctx.clone())))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_calls_ignores_the_old_one() {
        let o = |x: &str| Some(x.to_owned());
        let server = (o("g"), "vc".to_owned());
        assert!(stale_voice_state(Some(&server), false, &None, &None)); // the DM call's leave, before the new channel's state
        assert!(stale_voice_state(Some(&server), true, &None, &None)); // ... or after it
        assert!(stale_voice_state(Some(&server), false, &None, &o("dm"))); // still placed in the DM call
        assert!(!stale_voice_state(Some(&server), false, &o("g"), &o("vc"))); // in the new channel
        assert!(!stale_voice_state(Some(&server), true, &o("g"), &None)); // disconnected from it for real
        assert!(!stale_voice_state(None, true, &None, &None)); // not in a call: nothing to protect
    }

    #[test]
    fn upload_time_left() {
        assert_eq!(time_left(0, 100, Duration::from_secs(5)), None); // nothing sent yet
        assert_eq!(time_left(10, 100, Duration::from_millis(500)), None); // too early to tell
        assert_eq!(time_left(25, 100, Duration::from_secs(5)), Some(15.0)); // 5 B/s, 75 B to go
    }

    #[test]
    fn image_cache_drops_what_is_not_drawn() {
        let ctx = egui::Context::default();
        let cache = ImageCache::default();
        let old = std::time::Instant::now() - Duration::from_secs(61);
        for (uri, used) in [("https://x/a.gif#3", old), ("https://x/b.png", old), ("https://x/c.png", std::time::Instant::now())] {
            let h = ctx.load_texture(uri, egui::ColorImage::filled([1, 1], Color32::BLACK), Default::default());
            cache.0.lock().insert((uri.into(), Default::default()), (egui::load::SizedTexture::new(h.id(), Vec2::splat(1.0)), h, used));
        }
        cache.evict(&ctx);
        assert_eq!(cache.0.lock().keys().map(|(u, _)| u.as_str()).collect::<Vec<_>>(), ["https://x/c.png"]);
        assert_eq!(animation_base("https://x/a.gif#3"), "https://x/a.gif");
    }

    #[test]
    fn formats_times() {
        let now = chrono::Local::now().timestamp();
        assert!(fmt_time(now, true).starts_with("Today at "));
        assert!(fmt_time(now - 86_400, false).starts_with("Yesterday at "));
        let old = chrono::NaiveDate::from_ymd_opt(2024, 3, 5).unwrap().and_hms_opt(14, 7, 0).unwrap()
            .and_local_timezone(chrono::Local).unwrap().timestamp();
        assert_eq!(fmt_time(old, true), "Mar 5, 14:07");
        assert_eq!(fmt_time(old, false), "Mar 5, 2:07 PM");
        assert_eq!(capitalise("steam"), "Steam");
        assert_eq!(fmt_size(1_174_405), "1.12 MB");
        assert_eq!(fmt_size(2048), "2.0 KB");
        assert_eq!((fmt_count(0), fmt_count(999), fmt_count(1000), fmt_count(1234567)), ("0".into(), "999".into(), "1,000".into(), "1,234,567".into()));
        assert_eq!(split_links("see https://a.b/c now"), [(false, "see "), (true, "https://a.b/c"), (false, " now")]);
        assert_eq!(split_links("http://x"), [(true, "http://x")]);
        assert_eq!(split_links("no links"), [(false, "no links")]);
        assert_eq!(split_links("in (https://a.b/c), or <https://d.e>!"),
            [(false, "in ("), (true, "https://a.b/c"), (false, "), or <"), (true, "https://d.e"), (false, ">!")]);
    }

    /// Author names ask Noto Sans for weight 700: the variable font has to honour it (bold is wider).
    #[test]
    fn bold_names_are_bold() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        ctx.run_ui(Default::default(), |ui| {
            let width = |t: RichText| egui::WidgetText::from(t).into_galley(ui, None, f32::INFINITY, TextStyle::Body).size().x;
            let (plain, bold) = (width(RichText::new("LegendaryJ_945").size(16.0)), width(RichText::new("LegendaryJ_945").size(16.0).variation(b"wght", 700.0)));
            assert!(bold > plain * 1.03, "bold {bold} vs regular {plain}");
        }).textures_delta.clear(); // egui panics if font textures are dropped unapplied
    }

    #[test]
    fn mentions_suggest_and_expand() {
        let people = vec![
            MentionCandidate { id: "111".into(), name: "Varmite".into(), username: "varmite".into(), avatar: String::new() },
            MentionCandidate { id: "222".into(), name: "John".into(), username: "john.doe".into(), avatar: String::new() },
            MentionCandidate { id: "333".into(), name: "Everyone Bot".into(), username: "everyone_bot".into(), avatar: String::new() },
        ];
        let (at, list) = suggest_mentions("hey @va", &people, 8).unwrap();
        assert_eq!((at, list), (4, vec![0]));
        assert!(suggest_mentions("hey @", &people, 8).is_some()); // bare @ lists members
        assert!(suggest_mentions("mail@va", &people, 8).is_none()); // mid-word email
        assert!(suggest_mentions("hey @everyone", &people, 8).is_none()); // never hijack @everyone or @here on Enter
        assert!(suggest_mentions("hey @here", &people, 8).is_none());

        let table: Vec<(String, String, String)> = people.iter().map(|p| (p.id.clone(), p.username.clone(), p.name.clone())).collect();
        assert_eq!(expand_mentions("hi @varmite!", &table), "hi <@111>!");
        assert_eq!(expand_mentions("hi @Varmite. and @john.doe.", &table), "hi <@111>. and <@222>.");
        assert_eq!(expand_mentions("email a@varmite.com @everyone `@varmite` @unknown", &table),
            "email a@varmite.com @everyone `@varmite` @unknown");
    }

    #[test]
    fn last_call_round_trip() {
        let p = std::env::temp_dir().join(format!("dancord-last-call-{}.json", std::process::id()));
        save_last_call(Some(p.clone()), Some("123"), "456");
        assert_eq!(take_last_call(Some(p.clone())), Some((Some("123".into()), "456".into())));
        assert_eq!(take_last_call(Some(p.clone())), None); // consumed once
        save_last_call(Some(p.clone()), None, "789");
        assert_eq!(take_last_call(Some(p.clone())), Some((None, "789".into())));
        clear_last_call(Some(p));
    }

    #[test]
    fn message_box_hides_emoji_glyphs() {
        let ctx = egui::Context::default();
        ctx.run_ui(Default::default(), |ui| {
            let text = String::from("hi 👋🏽!");
            let galley = emoji_layouter(ui, &text, 300.0);
            let colors: Vec<(String, Color32)> = galley.job.sections.iter()
                .map(|s| (galley.job.text[s.byte_range.start.0..s.byte_range.end.0].to_owned(), s.format.color)).collect();
            assert_eq!(colors, [("hi ".into(), TEXT), ("👋".into(), Color32::TRANSPARENT), ("🏽".into(), Color32::TRANSPARENT), ("!".into(), TEXT)]);
            assert_eq!(galley.text(), text); // cursor positions still match the real text
        }).textures_delta.clear();
    }

    /// Creates a completely headless `App` in memory (no window, no OpenGL, no tray icon, no network threads, no audio sink, no disk access).
    fn headless_app() -> (App, Receiver<String>) {
        let ctx = egui::Context::default();
        apply_theme(&ctx);
        install_fonts(&ctx);
        let images = Arc::new(ImageCache::default());
        ctx.add_texture_loader(images.clone());
        let (tx, rx) = channel();
        let (gw_tx, gw_rx) = channel();
        let app = App {
            ctx: ctx.clone(), tx, rx, token: Some("headless-token".into()), token_input: String::new(),
            me: "Tester".into(), me_avatar: String::new(), me_id: "100".into(), presence: HashMap::new(), nitro: false,
            settings: plugins::Settings::default(), show_settings: false, show_members: true, collapsed: HashSet::new(),
            pane: Pane::List, touch: Touch::default(), member_lists: HashMap::new(), relationships: HashMap::new(),
            friends_tab: 0, friend_name: String::new(), friend_result: None, unfriend: None, update: None, updating: None,
            update_note: None, camera_sent: false, tile_tex: HashMap::new(), go_live: None, share: Default::default(),
            viewer: None, status: String::new(), gw: Some(gw_tx), gw_done: None, users: HashMap::new(),
            usernames: HashMap::new(), in_voice: HashMap::new(), joining: None, reconnect: None, voice_session: None,
            voice_server: None, ring_on_join: false, self_mute: false, self_deaf: false, call: None, incoming: None,
            voice_flags: HashMap::new(), sharing: None, watching: None, pending_watch: None, stream_frame: Arc::default(),
            stream_tex: None, reply_to: None, more: More::default(), editing: HashMap::new(), delete_box: None, typing: HashMap::new(),
            typing_sent: std::time::Instant::now() - Duration::from_secs(60), history_done: Default::default(),
            scrolled_back: HashSet::new(), loading_older: None, menu: None, profile: None, settings_tab: 0, devices: None,
            zoom_draft: None, dm_filter: String::new(), guilds: Vec::new(), guild: 0, channel: None, msgs: HashMap::new(),
            input: String::new(), picker: None, pins: None, invites: HashMap::new(), joining_invites: HashSet::new(),
            join_box: None, go_to: None, tray: None, rang: false, suggest_pick: 0, suggest_hidden: String::new(), picker_edit: false, gif_query: String::new(),
            gifs: Vec::new(), playing: None, uploads: Vec::new(), overlay: (std::time::Instant::now(), None),
            overlay_failed: false, video: None, video_volume: 1.0, video_prev_volume: 1.0, video_fullscreen: None,
            video_vol_drag: false, sounds: Default::default(), last_channel: HashMap::new(), unread: HashSet::new(),
            mentions: HashMap::new(), ctx_menu: None, paste_down: false, staged: HashMap::new(), too_big: false,
            msg_heights: HashMap::new(), invited: HashSet::new(), invite_box: None, server_settings: None,
            email: String::new(), password: String::new(), mfa_ticket: None, mfa_code: String::new(),
            qr: None, qr_user: String::new(), qr_stop: Arc::default(), images,
            logo: ctx.load_texture("logo", egui::ColorImage::from_rgba_unmultiplied([16, 16], &logo::logo_rgba(16)), Default::default()),
        };
        (app, gw_rx)
    }

    fn headless_frame(app: &mut App, mut raw: egui::RawInput) {
        use eframe::App as _;
        raw.screen_rect.get_or_insert(Rect::from_min_size(egui::Pos2::ZERO, vec2(1100.0, 700.0)));
        while let Ok(ev) = app.rx.try_recv() { app.handle(ev); }
        let ctx = app.ctx.clone();
        app.raw_input_hook(&ctx, &mut raw);
        ctx.run_ui(raw, |ui| {
            if let Some(ch) = app.channel.clone().filter(|_| ui.input(|i| i.focused)) {
                app.unread.remove(&ch);
                app.mentions.remove(&ch);
            }
            app.update_bar(ui);
            if app.token.is_some() { app.main_ui(ui); } else { app.login_ui(ui); }
        }).textures_delta.clear();
    }

    fn test_guild(id: &str, name: &str, channels: Vec<discord::Channel>) -> Guild {
        Guild { id: id.into(), name: name.into(), icon: String::new(), channels, emojis: Vec::new(),
            stickers: Vec::new(), roles: HashMap::new(), owner: String::new() }
    }

    fn test_channel(id: &str, name: &str, voice: bool) -> discord::Channel {
        discord::Channel { id: id.into(), name: name.into(), icon: String::new(), user_id: String::new(),
            voice, members: Vec::new(), owner: String::new(), category: String::new() }
    }

    fn test_msg(id: &str, ch: &str, author_id: &str, content: &str, dm: bool) -> Msg {
        Msg { id: id.into(), channel_id: ch.into(), author_id: author_id.into(), author: "Alice".into(),
            username: "alice".into(), avatar: String::new(), content: content.into(), raw: content.into(),
            when: 1_700_000_000, dm, mentioned: Vec::new(), media: Vec::new(), attachments: 0, edited: None,
            deleted: false, history: Vec::new(), reply: None, forwarded: false, reactions: Vec::new(), kind: 0 }
    }

    #[test]
    fn headless_ui_preserves_edit_on_overlay_escape() {
        let (mut app, _gw) = headless_app();
        // Login screen renders headlessly without opening a window
        app.token = None;
        headless_frame(&mut app, egui::RawInput::default());
        app.token = Some("headless-token".into());

        app.handle(Ev::Ready {
            me: "Tester".into(), me_id: "100".into(), avatar: String::new(), status: "online".into(), nitro: false,
            guilds: vec![test_guild("@me", "Direct Messages", vec![]), test_guild("g1", "Server", vec![test_channel("c1", "# general", false)])],
            presences: vec![], live: true });
        app.guild = 1;
        app.channel = Some("c1".into());
        app.msgs.insert("c1".into(), vec![test_msg("m1", "c1", "100", "hello", false)]);
        app.input = "a draft".into();
        app.start_edit("c1", "m1");
        app.editing.get_mut("c1").unwrap().text = "draft edit in progress".into();
        app.picker = Some(Picker::Emoji);

        // First Escape closes the open emoji picker without wiping the message edit
        headless_frame(&mut app, press(Key::Escape));
        assert!(app.picker.is_none());
        assert_eq!(app.editing["c1"].text, "draft edit in progress");

        // Second Escape (with no overlay open) cancels the message edit; what was typed in the message box stays
        headless_frame(&mut app, press(Key::Escape));
        assert!(app.editing.is_empty());
        assert_eq!(app.input, "a draft");
    }

    fn press(key: Key) -> egui::RawInput {
        let mut r = egui::RawInput { focused: true, ..Default::default() };
        r.events.push(egui::Event::Key { key, physical_key: Some(key), pressed: true, repeat: false, modifiers: Modifiers::NONE });
        r
    }

    fn type_text(text: &str) -> egui::RawInput {
        egui::RawInput { focused: true, events: vec![egui::Event::Text(text.into())], ..Default::default() }
    }

    #[test]
    fn edits_in_place_like_discord() {
        let (mut app, _gw) = headless_app();
        let focused = |app: &App| app.ctx.memory(|m| m.focused());
        let idle = || egui::RawInput { focused: true, ..Default::default() };
        app.guilds = vec![test_guild("@me", "Direct Messages", vec![]), test_guild("g1", "Server", vec![test_channel("c1", "# general", false)])];
        app.guild = 1;
        app.channel = Some("c1".into());
        app.usernames.insert("200".into(), "alice".into());
        app.msgs.insert("c1".into(), vec![test_msg("m1", "c1", "100", "first", false), test_msg("m2", "c1", "100", "hi <@200>", false), test_msg("m3", "c1", "200", "yo", false)]);
        headless_frame(&mut app, idle());
        app.ctx.memory_mut(|m| m.request_focus(composer_id()));
        headless_frame(&mut app, idle());

        // Up in the empty message box: our last message, focused, cursor at its end
        headless_frame(&mut app, press(Key::ArrowUp));
        assert_eq!((app.editing["c1"].msg.as_str(), app.editing["c1"].text.as_str()), ("m2", "hi @alice"));
        assert_eq!(focused(&app), Some(edit_id("m2")));
        headless_frame(&mut app, idle());
        headless_frame(&mut app, type_text(" :smi"));
        assert_eq!(app.editing["c1"].text, "hi @alice :smi");
        assert!(app.input.is_empty());

        // Escape hides the emoji suggestions first, and the edit goes on; once the text changes they're back and Enter picks one
        headless_frame(&mut app, idle());
        headless_frame(&mut app, press(Key::Escape));
        assert_eq!((app.suggest_hidden.as_str(), focused(&app)), ("hi @alice :smi", Some(edit_id("m2"))));
        headless_frame(&mut app, type_text("l"));
        headless_frame(&mut app, press(Key::Enter));
        assert!(!app.editing["c1"].text.contains(":smil") && app.editing["c1"].text.ends_with(' '), "{}", app.editing["c1"].text);
        assert_eq!(app.outgoing("c1", "hi @alice"), "hi <@200>");

        // Discord has it: the new text shows, the box closes, and the focus is back in the message box
        app.handle(Ev::Edited(serde_json::json!({"id": "m2", "channel_id": "c1", "content": "new", "edited_timestamp": "2026-01-01T00:00:00+00:00"})));
        assert!(app.editing.is_empty() && app.msgs["c1"][1].content == "new" && app.msgs["c1"][1].edited.is_some());
        assert_eq!(focused(&app), Some(composer_id()));

        // Enter with nothing changed just closes it
        app.start_edit("c1", "m1");
        headless_frame(&mut app, idle());
        headless_frame(&mut app, press(Key::Enter));
        assert!(app.editing.is_empty() && app.delete_box.is_none());

        // Nothing left: asks before deleting, and Escape there goes back to the edit
        app.start_edit("c1", "m1");
        app.editing.get_mut("c1").unwrap().text.clear();
        headless_frame(&mut app, idle());
        headless_frame(&mut app, press(Key::Enter));
        assert_eq!(app.delete_box, Some(("c1".into(), "m1".into())));
        headless_frame(&mut app, press(Key::Escape));
        assert!(app.delete_box.is_none() && app.editing.contains_key("c1"));
        assert_eq!(focused(&app), Some(edit_id("m1")));

        // deleted meanwhile, from another device
        app.handle(Ev::Delete { channel_id: "c1".into(), id: "m1".into() });
        assert!(app.editing.is_empty());

        // a custom emoji is edited by its name
        app.guilds[1].emojis.push(discord::Emoji { name: "pog".into(), id: "5".into(), code: "<:pog:5>".into(), url: String::new(), animated: false });
        app.msgs.get_mut("c1").unwrap()[0].raw = "a <:pog:5>".into();
        app.start_edit("c1", "m2");
        assert_eq!(app.editing["c1"].text, "a :pog:");
        assert_eq!(app.outgoing("c1", "a :pog:"), "a <:pog:5>");
    }

    #[test]
    fn mute_persists_before_and_across_voice_channels() {
        let (mut app, gw) = headless_app();
        // Pre-mute before joining any call
        app.apply_call_clicks(CallClicks { mute: true, ..Default::default() });
        assert!(app.self_mute && !app.self_deaf);

        app.join_call(Some("g1".into()), "vc1".into());
        let cmd1: serde_json::Value = serde_json::from_str(&gw.try_recv().unwrap()).unwrap();
        assert_eq!((cmd1["op"].as_u64(), cmd1["d"]["channel_id"].as_str(), cmd1["d"]["self_mute"].as_bool()), (Some(4), Some("vc1"), Some(true)));

        // Deafen mid-call, then switch to another voice channel: both self_mute and self_deaf stay true
        app.apply_call_clicks(CallClicks { deaf: true, ..Default::default() });
        assert!(app.self_mute && app.self_deaf);
        let _ = gw.try_recv();
        app.join_call(Some("g1".into()), "vc2".into());
        let cmd2: serde_json::Value = serde_json::from_str(&gw.try_recv().unwrap()).unwrap();
        assert_eq!((cmd2["d"]["channel_id"].as_str(), cmd2["d"]["self_mute"].as_bool(), cmd2["d"]["self_deaf"].as_bool()),
            (Some("vc2"), Some(true), Some(true)));
    }

    #[test]
    fn headless_events_new_dm_history_and_ready_reanchor() {
        let (mut app, _gw) = headless_app();
        app.handle(Ev::Ready {
            me: "Tester".into(), me_id: "100".into(), avatar: String::new(), status: "online".into(), nitro: false,
            guilds: vec![
                test_guild("@me", "Direct Messages", vec![]),
                test_guild("g1", "Alpha", vec![test_channel("c1", "# one", false)]),
                test_guild("g2", "Beta", vec![test_channel("c2", "# two", false)]),
            ],
            presences: vec![], live: true });
        app.guild = 2;
        app.channel = Some("c2".into());

        // Live READY where Alpha is temporarily unavailable: Beta shifts from index 2 -> 1, app.guild follows it
        app.handle(Ev::Ready {
            me: "Tester".into(), me_id: "100".into(), avatar: String::new(), status: "online".into(), nitro: false,
            guilds: vec![
                test_guild("@me", "Direct Messages", vec![]),
                test_guild("g2", "Beta", vec![test_channel("c2", "# two", false)]),
            ],
            presences: vec![], live: true });
        assert_eq!((app.guild, app.channel.as_deref()), (1, Some("c2")));

        // Brand-new incoming DM via CHANNEL_CREATE + MESSAGE_CREATE appears in DMs and clears badge when viewed
        let mut dm = test_channel("dm9", "Alice", false);
        dm.user_id = "200".into();
        app.handle(Ev::ChannelUpsert { guild_id: None, channel: dm });
        assert_eq!(app.guilds[0].channels[0].id, "dm9");
        app.handle(Ev::Message(test_msg("m1", "dm9", "200", "hey!", true)));
        assert_eq!(app.mentions.get("dm9"), Some(&1));

        app.guild = 0;
        app.msgs.insert("dm9".into(), vec![test_msg("m1", "dm9", "200", "hey!", true)]);
        app.channel = Some("dm9".into());
        headless_frame(&mut app, egui::RawInput { focused: true, ..Default::default() });
        assert!(!app.mentions.contains_key("dm9") && !app.unread.contains("dm9"));

        // History arriving after a live gateway message keeps the live message, and failed Older resets loading_older
        app.msgs.insert("c2".into(), vec![test_msg("live", "c2", "200", "arrived first", false)]);
        app.handle(Ev::History("c2".into(), Ok(vec![test_msg("old", "c2", "200", "older", false)])));
        let ids: Vec<&str> = app.msgs["c2"].iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["old", "live"]);
        assert!(app.history_done.contains("c2"));

        app.loading_older = Some("c2".into());
        app.handle(Ev::Older("c2".into(), "old".into(), Err("offline".into())));
        app.handle(Ev::Older("c2".into(), "gone".into(), Ok(vec![test_msg("stray", "c2", "200", "x", false)]))); // the list was replaced since: doesn't fit
        assert_eq!(app.msgs["c2"].len(), 2);
        app.handle(Ev::Older("c2".into(), "old".into(), Ok(vec![test_msg("older", "c2", "200", "x", false)])));
        assert_eq!(app.msgs["c2"][0].id, "older");
        assert!(app.loading_older.is_none());
    }

    #[test]
    fn right_click_menu_rows_click() {
        let (mut app, _gw) = headless_app();
        app.guilds = vec![test_guild("@me", "Direct Messages", vec![]), test_guild("g1", "Server", vec![test_channel("c1", "# general", false)])];
        app.guild = 1;
        app.channel = Some("c1".into());
        app.msgs.insert("c1".into(), vec![test_msg("m1", "c1", "200", "hello", false)]);
        let mouse = |app: &mut App, pos: egui::Pos2, pressed: Option<bool>| {
            let mut events = vec![egui::Event::PointerMoved(pos)];
            if let Some(pressed) = pressed { events.push(egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE }); }
            headless_frame(app, egui::RawInput { focused: true, events, ..Default::default() });
        };
        // a spot in the open menu, `up` from its bottom edge, with the mouse already there
        let hover = |app: &mut App, menu: &str, up: f32| {
            for _ in 0..3 { mouse(app, egui::Pos2::ZERO, None); }
            let card = app.ctx.memory(|m| m.area_rect(egui::Id::unique(menu))).unwrap();
            let at = card.left_bottom() + vec2(40.0, -up);
            for _ in 0..2 { mouse(app, at, None); }
            at
        };
        let msg_menu = || Some(MsgMenu { id: "m1".into(), own: false, content: "hello".into(), author: "Alice".into(), pos: egui::pos2(500.0, 600.0), video_link: None });

        // Reply: still open on the press, done on the release
        app.menu = msg_menu();
        let at = hover(&mut app, "msg-menu", 192.0);
        mouse(&mut app, at, Some(true));
        assert!(app.menu.is_some());
        mouse(&mut app, at, Some(false));
        assert!(app.menu.is_none());
        assert_eq!(app.reply_to, Some(("m1".into(), "Alice".into(), true)));

        // a person's menu: its last row, Copy User ID
        app.ctx_menu = Some(CtxMenu { target: Target::User { id: "200".into() }, pos: egui::pos2(500.0, 600.0), confirm: None });
        let at = hover(&mut app, "ctx-menu", 21.0);
        mouse(&mut app, at, Some(true));
        assert!(app.ctx_menu.is_some());
        mouse(&mut app, at, Some(false));
        assert!(app.ctx_menu.is_none());

        // a press outside closes it, and so does Escape with the mouse on it
        app.menu = msg_menu();
        hover(&mut app, "msg-menu", 192.0);
        mouse(&mut app, egui::pos2(5.0, 5.0), None);
        mouse(&mut app, egui::pos2(5.0, 5.0), Some(true));
        assert!(app.menu.is_none());
        mouse(&mut app, egui::pos2(5.0, 5.0), Some(false));
        app.menu = msg_menu();
        hover(&mut app, "msg-menu", 192.0);
        headless_frame(&mut app, press(Key::Escape));
        assert!(app.menu.is_none());
    }

    #[test]
    fn springs_settle_and_turn_round_smoothly() {
        for feel in [SMOOTH, SNAPPY, BOUNCY] {
            let mut s = (0.0, 0.0);
            for _ in 0..6 { s = spring_step(s, 1.0, feel, 1.0 / 60.0); }
            // twice as many half frames: the same place
            let mut half = (0.0, 0.0);
            for _ in 0..12 { half = spring_step(half, 1.0, feel, 1.0 / 120.0); }
            assert!((s.0 - half.0).abs() < 1e-3 && (s.1 - half.1).abs() < 0.02, "{s:?} {half:?}");
            // called back on the way: no jump, and still moving on for a moment
            let back = spring_step(s, 0.0, feel, 1.0 / 600.0);
            assert!((back.0 - s.0).abs() < 0.02 && back.1 > 0.0, "{s:?} {back:?}");
            for _ in 0..90 { s = spring_step(s, 0.0, feel, 1.0 / 60.0); assert!(s.0.abs() < 1.5); }
            assert!(s.0.abs() < 1e-3 && s.1.abs() < 0.02, "{s:?}");
        }
        // Windows' animation effects off: there at once, nothing left moving
        let ctx = egui::Context::default();
        ctx.global_style_mut(|s| s.animation_time = 0.0);
        ctx.run_ui(Default::default(), |ui| {
            let id = egui::Id::unique("x");
            assert_eq!((spring(ui.ctx(), id, 0.0, SMOOTH), spring(ui.ctx(), id, 1.0, SMOOTH)), (0.0, 1.0));
        }).textures_delta.clear();
    }

    /// A message that comes while the chat is at its end: the list is where it was, then glides up to its new place.
    #[test]
    fn new_messages_glide_in() {
        let (mut app, _gw) = headless_app();
        app.ctx.global_style_mut(|s| s.animation_time = 0.2);
        app.guilds = vec![test_guild("@me", "Direct Messages", vec![]), test_guild("g1", "Server", vec![test_channel("c1", "# general", false)])];
        (app.guild, app.channel) = (1, Some("c1".into()));
        let msgs = (0..40).map(|i| test_msg(&format!("m{i}"), "c1", "200", "hello", false)).collect();
        app.msgs.insert("c1".into(), msgs);
        let by = |app: &App| app.ctx.data(|d| d.get_temp::<Spring>(egui::Id::unique(("glide", "c1")).with("by"))).map_or(0.0, |s| s.x);
        for _ in 0..5 { headless_frame(&mut app, egui::RawInput::default()); }
        assert_eq!((by(&app), app.more.fresh.is_none()), (0.0, true)); // opening a channel moves nothing
        app.msgs.get_mut("c1").unwrap().push(test_msg("new", "c1", "201", "hi", false));
        headless_frame(&mut app, egui::RawInput::default());
        assert!(by(&app) > 20.0 && app.more.fresh.as_ref().is_some_and(|(id, _)| id == "new"), "{}", by(&app));
        for _ in 0..60 { headless_frame(&mut app, egui::RawInput::default()); }
        assert_eq!(by(&app), 0.0);
    }

    /// The phone layout: both screens show while one slides over the other, then only the new one is kept.
    #[test]
    fn phone_screens_slide_over_each_other() {
        let (mut app, _gw) = headless_app();
        app.ctx.global_style_mut(|s| s.animation_time = 0.2);
        app.guilds = vec![test_guild("@me", "Direct Messages", vec![]), test_guild("g1", "Server", vec![test_channel("c1", "# general", false)])];
        (app.guild, app.channel, app.pane) = (1, Some("c1".into()), Pane::List);
        let phone = || egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 700.0))), ..Default::default() };
        for _ in 0..3 { headless_frame(&mut app, phone()); }
        assert!(app.more.left.is_none());
        for pane in [Pane::Chat, Pane::List, Pane::Chat, Pane::Members] { // back, or on, before it's there
            app.pane = pane;
            for _ in 0..4 { headless_frame(&mut app, phone()); }
            assert!(app.more.left.as_ref().is_some_and(|l| l.0 != pane) && app.more.shown.as_ref().is_some_and(|s| s.0 == pane));
        }
        for _ in 0..60 { headless_frame(&mut app, phone()); }
        assert!(app.more.left.is_none());
    }

    #[test]
    fn closed_popups_fade_out() {
        let (mut app, _gw) = headless_app();
        app.ctx.global_style_mut(|s| s.animation_time = 0.2); // also where Windows has animations turned off
        app.guilds = vec![test_guild("@me", "Direct Messages", vec![])];
        app.show_settings = true;
        for _ in 0..3 { headless_frame(&mut app, egui::RawInput::default()); }
        assert!(app.more.ghosts["settings"].open);
        headless_frame(&mut app, press(Key::Escape));
        headless_frame(&mut app, egui::RawInput::default());
        assert!(!app.show_settings && !app.more.ghosts["settings"].open);
        for _ in 0..30 { headless_frame(&mut app, egui::RawInput::default()); } // half a second
        assert!(app.more.ghosts.is_empty());
    }

    #[test]
    fn formatted_messages_and_spoilers_draw() {
        assert_eq!(one_line("**hi** ||secret|| there\nmore", true), "hi (spoiler) there");
        assert_eq!((fmt_relative(100, 40), fmt_relative(40, 101), fmt_relative(0, 7200)), ("in 1 minute".into(), "1 minute ago".into(), "2 hours ago".into()));
        assert_eq!(fmt_relative(i64::MIN, i64::MAX).split(' ').nth(1), Some("years"));
        assert_eq!(fmt_stamp(i64::MAX, 'f', true), ""); // out of range: nothing, no panic

        let (mut app, _gw) = headless_app();
        app.guilds = vec![test_guild("@me", "Direct Messages", vec![]), test_guild("g1", "Server", vec![test_channel("c1", "# general", false)])];
        (app.guild, app.channel) = (1, Some("c1".into()));
        let text = "# Title\n**b** *i* __u__ ~~s~~ `c` <t:0:R> [x](https://a.b) 😀\n> quote\n- item\n-# small\n```rs\ncode\n```";
        app.msgs.insert("c1".into(), vec![test_msg("m1", "c1", "200", text, false), test_msg("m2", "c1", "200", "||hidden||", false), test_msg("m3", "c1", "200", "😀", false)]);
        for _ in 0..2 { headless_frame(&mut app, egui::RawInput::default()); }

        // a click opens that spoiler only
        let id = |m: &str| egui::Id::unique("spoiler").with((m, 0usize));
        let open = |app: &App, m: &str| app.ctx.data(|d| d.get_temp::<bool>(id(m)).unwrap_or(false));
        assert!(!open(&app, "m2"));
        'found: for y in (60..640).step_by(6) {
            let pos = egui::pos2(460.0, y as f32);
            for pressed in [None, Some(true), Some(false)] {
                let mut events = vec![egui::Event::PointerMoved(pos)];
                if let Some(pressed) = pressed { events.push(egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE }); }
                headless_frame(&mut app, egui::RawInput { focused: true, events, ..Default::default() });
            }
            if open(&app, "m2") { break 'found; }
        }
        assert!(open(&app, "m2") && !open(&app, "m1"));
    }

    #[cfg(windows)]
    #[test]
    fn overlay_goes_where_asked() {
        let room = Rect::from_min_max(egui::pos2(-1920.0, 0.0), egui::pos2(0.0, 1080.0)); // a second screen, left of the main one
        let at = |i| spot(i, room, vec2(300.0, 200.0));
        assert_eq!((at(0).min, at(8).max), (room.min, room.max));
        assert_eq!((at(2).right_top(), at(6).left_bottom()), (room.right_top(), room.left_bottom()));
        assert_eq!((at(5).right(), at(5).center().y, at(1).center().x), (0.0, 540.0, -960.0));
    }

    #[test]
    fn camera_tiles_fill_the_window() {
        let wide = vec2(1280.0, 720.0);
        for (w, h) in [(640.0, 400.0), (1600.0, 300.0), (300.0, 900.0), (220.0, 140.0)] {
            let area = Rect::from_min_size(egui::pos2(50.0, 70.0), vec2(w, h));
            for n in 1..=9 {
                let tiles = tile_grid(area, &vec![wide; n]);
                assert_eq!(tiles.len(), n);
                for (i, t) in tiles.iter().enumerate() {
                    assert!(area.expand(0.1).contains_rect(*t) && t.bottom() + TILE_NAME <= area.bottom() + 0.1, "{n} in {w}x{h}: {t:?}");
                    assert!(t.area() > 0.0 && tiles[..i].iter().all(|o| !o.intersects(*t)), "{n} in {w}x{h}: {t:?}");
                }
            }
        }
        let two = |w, h| tile_grid(Rect::from_min_size(egui::Pos2::ZERO, vec2(w, h)), &[wide; 2]);
        assert_eq!(two(1600.0, 300.0)[0].top(), two(1600.0, 300.0)[1].top()); // a wide window: side by side
        assert_eq!(two(300.0, 900.0)[0].left(), two(300.0, 900.0)[1].left()); // a tall one: on top of each other
        assert!((two(4000.0, 1200.0)[0].width() - 1995.0).abs() < 1.0); // past the picture's own size
        assert!(tile_grid(Rect::ZERO, &[]).is_empty());
    }

    /// Dragging the stream window's corner: the window goes where the pointer does, smaller and bigger.
    #[test]
    fn stream_window_follows_the_drag() {
        let (mut app, _gw) = headless_app();
        app.guilds = vec![test_guild("@me", "Direct Messages", vec![])];
        app.watching = Some(StreamConn::new("guild:1:2:200".into()));
        app.stream_tex = Some(app.ctx.load_texture("stream", egui::ColorImage::filled([320, 180], Color32::RED), Default::default()));
        let frame = |app: &mut App, events: Vec<egui::Event>| headless_frame(app, egui::RawInput { focused: true, events, ..Default::default() });
        let window = |app: &App| app.ctx.memory(|m| m.area_rect(egui::Id::unique("stream"))).unwrap();
        for _ in 0..3 { frame(&mut app, vec![]); }
        for by in [vec2(-350.0, -200.0), vec2(300.0, 60.0)] {
            let (before, corner) = (window(&app), window(&app).max - vec2(2.0, 2.0));
            let button = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
            frame(&mut app, vec![egui::Event::PointerMoved(corner)]);
            frame(&mut app, vec![button(corner, true)]);
            for i in 1..=4 { frame(&mut app, vec![egui::Event::PointerMoved(corner + by * i as f32 / 4.0)]); }
            frame(&mut app, vec![button(corner + by, false)]);
            for _ in 0..3 { frame(&mut app, vec![]); }
            let grew = window(&app).size() - before.size();
            assert!((grew - by).length() < 12.0, "dragged {by:?}, window changed {grew:?}");
        }
    }

    /// A long message with a link or an emoji in it has to wrap like any other.
    #[test]
    fn mixed_text_wraps() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        ctx.run_ui(Default::default(), |ui| {
            ui.set_max_width(300.0);
            let r = ui.scope(|ui| message_text(ui, "m", &format!("{} https://a.b/c 😀 **{}**", "word ".repeat(40), "bold ".repeat(40)), 16.0, TEXT, true, |_| {})).response.rect;
            assert!(r.width() <= 301.0 && r.height() > 100.0, "{r:?}");
        }).textures_delta.clear();
    }

    #[test]
    fn jumps_to_old_messages_and_back() {
        let (mut app, _gw) = headless_app();
        app.guilds = vec![test_guild("@me", "Direct Messages", vec![test_channel("d1", "Bob", false)]), test_guild("g1", "Server", vec![test_channel("11", "# general", false)])];
        let page = |from: u64, n: u64| (from..from + n).map(|i| test_msg(&i.to_string(), "11", "200", "x", false)).collect::<Vec<_>>();
        app.msgs.insert("11".into(), page(900, 5));
        (app.guild, app.channel) = (1, Some("11".into()));

        // far back: only those messages, and new ones wait until we're back
        app.handle(Ev::Around { channel: "11".into(), id: "125".into(), list: Ok(page(100, 50)) });
        assert!(app.more.old_view.contains("11") && app.msgs["11"].len() == 50);
        app.handle(Ev::Message(test_msg("905", "11", "200", "new <@100>", false)));
        assert!(app.unread.contains("11")); // not on screen, so it counts as unread
        app.handle(Ev::History("11".into(), Ok(page(850, 50)))); // a late answer mustn't mix in
        assert_eq!(app.msgs["11"].last().unwrap().id, "149");
        for _ in 0..3 { headless_frame(&mut app, egui::RawInput::default()); }
        assert!(app.more.jump.as_ref().is_some_and(|(id, since)| id == "125" && since.is_some())); // drawn, so scrolled to

        // near the end: what's newer follows on, no "older messages" mode
        app.msgs.insert("11".into(), page(900, 5));
        app.handle(Ev::Around { channel: "11".into(), id: "895".into(), list: Ok(page(880, 22)) });
        assert!(!app.more.old_view.contains("11"));
        let ids: Vec<u64> = app.msgs["11"].iter().map(|m| snowflake(&m.id)).collect();
        assert_eq!(ids, (880..905).collect::<Vec<_>>());

        // from the DMs, a message that's loaded: straight to its server and channel
        (app.guild, app.channel) = (0, None);
        app.jump_to("11", "890");
        assert_eq!((app.guild, app.channel.as_deref(), app.more.jump.as_ref().map(|j| j.0.as_str())), (1, Some("11"), Some("890")));
        app.jump_to("nowhere", "1");
        assert!(!app.msgs.contains_key("nowhere") && app.status.contains("can't open"));

        // a reply to "X joined the server.", or to someone whose messages are hidden: doesn't stay waiting
        let mut joined = test_msg("890", "11", "200", "", false);
        joined.kind = 7;
        app.msgs.insert("11".into(), vec![joined, test_msg("891", "11", "300", "x", false)]);
        for _ in 0..2 { headless_frame(&mut app, egui::RawInput::default()); }
        assert!(app.more.jump.as_ref().unwrap().1.is_some());
        (app.settings.no_blocked, app.more.jump) = (true, Some(("891".into(), None)));
        app.relationships.insert("300".into(), discord::BLOCKED);
        headless_frame(&mut app, egui::RawInput::default());
        assert!(app.more.jump.is_none());
    }

    #[test]
    fn quick_switcher_and_drafts() {
        let (mut app, _gw) = headless_app();
        app.guilds = vec![test_guild("@me", "Direct Messages", vec![test_channel("d1", "Generous Bob", false)]),
            test_guild("g1", "Rustaceans", vec![test_channel("c1", "# general", false), test_channel("c2", "# help", false), test_channel("v1", "🔊 gen", true)])];
        for c in ["d1", "c1", "c2"] { app.msgs.insert(c.into(), vec![]); } // loaded: no network
        let ids = |app: &App, q: &str| app.switch_matches(q).into_iter().map(|m| m.0).collect::<Vec<_>>();
        assert_eq!(ids(&app, "#GEN"), ["d1", "c1"]);
        assert_eq!(ids(&app, "rust"), ["c1", "c2"]); // a server's name finds its channels
        app.mentions.insert("c2".into(), 1);
        assert_eq!(ids(&app, "")[0], "c2"); // waiting for us: first

        app.go_to_channel("d1");
        app.input = "half a thought".into();
        app.reply_to = Some(("m".into(), "Bob".into(), true));
        let mut k = press(Key::K);
        if let egui::Event::Key { modifiers, .. } = &mut k.events[0] { *modifiers = Modifiers::CTRL | Modifiers::COMMAND; }
        headless_frame(&mut app, k);
        assert!(app.more.switcher.is_some());
        app.guilds[0].channels.push(test_channel("d9", "Aaron", false));
        app.mentions.insert("d9".into(), 5);
        headless_frame(&mut app, egui::RawInput::default());
        assert!(app.more.switcher.as_ref().unwrap().list.as_ref().unwrap().iter().all(|m| m.0 != "d9")); // a new message doesn't move the rows
        let mut both = type_text("help"); // typed and confirmed in one frame: goes by what's typed
        both.events.extend(press(Key::Enter).events);
        headless_frame(&mut app, both);
        assert!(app.more.switcher.is_none());
        assert_eq!((app.guild, app.channel.as_deref(), app.input.as_str()), (1, Some("c2"), ""));
        assert!(app.reply_to.is_none());
        app.go_to_channel("d1");
        assert_eq!(app.input, "half a thought");
    }

    #[test]
    fn status_blocking_and_notices() {
        let (mut app, gw) = headless_app();
        app.guilds = vec![test_guild("@me", "Direct Messages", vec![test_channel("d1", "Bob", false)]), test_guild("g1", "Server", vec![test_channel("c1", "# general", false)])];
        app.send_presence(true);
        assert!(gw.try_recv().is_err() && app.more.presence.lock().unwrap().is_empty()); // nothing picked here: Discord's own setting stands
        app.settings.status = "dnd".into();
        app.send_presence(true);
        assert!(app.more.presence.lock().unwrap().contains("dnd")); // the next session starts with it
        assert!(gw.try_recv().unwrap().contains(r#""status":"dnd""#));
        assert_eq!(app.presence["100"].status, "dnd");

        // a keyword pings like a mention; someone blocked never does
        app.settings.keywords = "dancord".into();
        app.relationships = HashMap::from([("200".into(), discord::FRIEND), ("300".into(), discord::BLOCKED), ("400".into(), discord::FRIEND)]);
        app.handle(Ev::Message(test_msg("1", "c1", "200", "Dancord is out", false)));
        app.handle(Ev::Message(test_msg("2", "c1", "300", "dancord", false)));
        assert_eq!(app.mentions.get("c1"), Some(&1));

        // only what others did is worth a notice
        app.settings.relationship_notifier = true;
        app.users.insert("200".into(), ("Bob".into(), String::new()));
        app.more.expected.insert("400".into());
        for id in ["200", "300", "400"] { app.handle(Ev::Relationship { id: id.into(), kind: None }); }
        app.handle(Ev::GuildGone("g1".into()));
        assert_eq!(app.more.notices, ["Bob is no longer your friend.", "You're no longer in Server."]);
        headless_frame(&mut app, egui::RawInput::default());
    }

    /// Everything that only shows with a plugin on, or a popup open, gets drawn once.
    #[test]
    fn extras_draw() {
        let (mut app, _gw) = headless_app();
        app.guilds = vec![test_guild("@me", "Direct Messages", vec![test_channel("d1", "Bob", false), test_channel("d2", "Eve", false)]), test_guild("g1", "Server", vec![test_channel("c1", "# general", false)])];
        for (_, field, ..) in plugins::PLUGINS { *field(&mut app.settings) = true; }
        app.settings.pinned_dms = vec!["d2".into()];
        app.relationships.insert("300".into(), discord::BLOCKED);
        let mut reply = test_msg("m2", "c1", "200", "yes", false);
        reply.reply = Some(discord::Reply { id: "m1".into(), author: "Bob".into(), text: "||no||".into() });
        let mut fwd = test_msg("m4", "c1", "200", "news", false);
        fwd.forwarded = true;
        app.msgs.insert("c1".into(), vec![test_msg("m1", "c1", "200", "hello", false), reply, test_msg("m3", "c1", "300", "from a blocked person", false), fwd]);
        app.typing.entry("d1".into()).or_default().insert("200".into(), std::time::Instant::now());
        app.handle(Ev::MemberList { guild_id: "g1".into(), ops: vec![], counts: (1234, 5678) });
        headless_frame(&mut app, egui::RawInput::default()); // the DMs
        (app.guild, app.channel) = (1, Some("c1".into()));
        app.more.search = Some(Search { guild: Some("g1".into()), channel: "c1".into(), text: "hi".into(), asked: "&content=hi".into(), loading: Some(1), focused: false, found: None });
        app.handle(Ev::Found(0, Ok((9, vec![])))); // an earlier search's answer
        assert!(app.more.search.as_ref().unwrap().found.is_none());
        for ask in [1, 1, 2] { // the second one comes again: ignored
            if ask == 2 { app.more.search.as_mut().unwrap().loading = Some(2); }
            app.handle(Ev::Found(ask, Ok((3, vec![test_msg("m1", "c1", "200", "**hi**", false)]))));
        }
        app.more.search.as_mut().unwrap().loading = Some(3);
        app.handle(Ev::Found(3, Err("offline".into()))); // keeps what's there
        assert!(matches!(&app.more.search.as_ref().unwrap().found, Some(Ok((3, l))) if l.len() == 2)); // the second page follows the first
        app.ctx_menu = Some(CtxMenu { target: Target::Me, pos: egui::pos2(20.0, 300.0), confirm: None });
        for _ in 0..2 { headless_frame(&mut app, egui::RawInput::default()); }
        assert!(app.msg_heights.contains_key("m4") && !app.msg_heights.contains_key("m3")); // NoBlockedMessages
    }

    #[test]
    fn days_are_looked_up_once() {
        let now = chrono::Local::now();
        let (d, secs) = local_day(now.timestamp()).unwrap();
        assert!(d == now.date_naive() && secs.contains(&now.timestamp()));
        for (at, same) in [(secs.start, true), (secs.end - 1, true), (secs.start - 1, false), (secs.end, false)] {
            assert_eq!(local_day(at).unwrap().0 == d, same);
        }
    }

    #[test]
    fn pictures_share_a_connection() {
        use egui::load::{BytesLoader as _, BytesPoll};
        use std::io::{BufRead as _, Write as _};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", server.local_addr().unwrap());
        let opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = opened.clone();
        std::thread::spawn(move || for s in server.incoming().flatten() {
            count.fetch_add(1, Ordering::Relaxed);
            std::thread::spawn(move || {
                let (mut lines, mut out, mut path) = (std::io::BufReader::new(s.try_clone().unwrap()).lines(), s, String::new());
                while let Some(Ok(line)) = lines.next() {
                    if let Some(p) = line.strip_prefix("GET ") { path = p.split(' ').next().unwrap().to_owned(); }
                    if line.is_empty() {
                        let status = if path == "/gone" { "404 Not Found" } else { "200 OK" };
                        write!(out, "HTTP/1.1 {status}\r\nContent-Type: image/png\r\nContent-Length: {}\r\n\r\n{path}", path.len()).unwrap();
                    }
                }
            });
        });
        let (ctx, images) = (egui::Context::default(), HttpImages::new());
        let get = |path: &str| {
            let t = std::time::Instant::now();
            loop {
                match images.load(&ctx, &format!("{base}{path}")) {
                    Ok(BytesPoll::Pending { .. }) => assert!(t.elapsed() < Duration::from_secs(10)),
                    Ok(BytesPoll::Ready { bytes, mime, .. }) => return Some((bytes.to_vec(), mime)),
                    Err(_) => return None,
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        for p in ["/a", "/b", "/c"] { assert_eq!(get(p), Some((p.as_bytes().to_vec(), Some("image/png".into())))); }
        assert_eq!(opened.load(Ordering::Relaxed), 1);
        assert_eq!(get("/gone"), None);
        assert!(images.load(&ctx, "bytes://x").is_err() && !images.has_pending());
    }
}
