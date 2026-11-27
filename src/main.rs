#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")] // no console window in release

mod auth;
mod discord;
mod logo;

use discord::{Ev, Guild, Msg};
use eframe::egui::{self, CentralPanel, Color32, Key, Panel, Rect, RichText, ScrollArea, Sense, TextEdit, Vec2};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

const MAX_MSGS: usize = 200; // per channel, keeps memory flat in busy channels

fn data_dir() -> Option<PathBuf> {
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

fn token_path() -> Option<PathBuf> {
    Some(data_dir()?.join("token"))
}

struct App {
    ctx: egui::Context,
    tx: Sender<Ev>,
    rx: Receiver<Ev>,
    token: Option<String>,
    token_input: String,
    me: String,
    status: String,
    guilds: Vec<Guild>,
    guild: usize,
    channel: Option<String>,
    msgs: HashMap<String, Vec<Msg>>,
    input: String,
    // login screen
    email: String,
    password: String,
    mfa_ticket: Option<String>,
    mfa_code: String,
    qr: Option<(usize, Vec<bool>)>,
    qr_user: String,
    qr_stop: Arc<AtomicBool>,
    logo: egui::TextureHandle,
}

impl App {
    fn new(ctx: egui::Context) -> Self {
        let (tx, rx) = channel();
        let token = std::env::var("DISCORD_TOKEN").ok()
            .or_else(|| std::fs::read_to_string(token_path()?).ok())
            .map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
        let mut app = App { ctx: ctx.clone(), tx, rx, token: None, token_input: String::new(), me: String::new(), status: String::new(),
            guilds: Vec::new(), guild: 0, channel: None, msgs: HashMap::new(), input: String::new(),
            email: String::new(), password: String::new(), mfa_ticket: None, mfa_code: String::new(),
            qr: None, qr_user: String::new(), qr_stop: Arc::default(),
            logo: ctx.load_texture("logo", egui::ColorImage::from_rgba_unmultiplied([128, 128], &logo::logo_rgba(128)), Default::default()) };
        match token { Some(t) => app.login(t), None => app.start_qr() }
        app
    }

    fn start_qr(&mut self) {
        self.qr_stop.store(true, Ordering::Relaxed); // stop any previous QR thread
        self.qr_stop = Arc::default();
        self.qr = None;
        self.qr_user.clear();
        let (stop, tx, ctx) = (self.qr_stop.clone(), self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || auth::run_qr(stop, tx, ctx));
    }

    fn login(&mut self, token: String) {
        self.qr_stop.store(true, Ordering::Relaxed);
        self.qr = None;
        self.mfa_ticket = None;
        self.password.clear();
        let (tx, ctx, t) = (self.tx.clone(), self.ctx.clone(), token.clone());
        std::thread::spawn(move || discord::run_gateway(t, tx, ctx));
        self.token = Some(token);
        self.status = "Connecting…".into();
    }

    fn handle(&mut self, ev: Ev) {
        match ev {
            Ev::Ready { me, guilds } => { log(&format!("Logged in as {me}")); self.me = me; self.guilds = guilds; self.status.clear(); self.save_token(); }
            Ev::Guild(g) => match self.guilds.iter_mut().find(|x| x.id == g.id) {
                Some(x) => *x = g,
                None => self.guilds.push(g),
            },
            Ev::Message(m) => if let Some(list) = self.msgs.get_mut(&m.channel_id) {
                list.push(m);
                if list.len() > MAX_MSGS { list.drain(..list.len() - MAX_MSGS); }
            },
            Ev::History(ch, list) => { self.msgs.insert(ch, list); }
            Ev::Status(s) => { log(&s); self.status = s; }
            Ev::AuthFailed => {
                self.token = None;
                if let Some(p) = token_path() { let _ = std::fs::remove_file(p); }
                self.status = "Login failed: invalid token.".into();
                self.start_qr();
            }
            Ev::Token(t) => { log("Got a token, connecting"); self.login(t); }
            Ev::Mfa(ticket) => { self.mfa_ticket = Some(ticket); self.status.clear(); }
            Ev::Qr(w, dark) => { self.qr = Some((w, dark)); self.qr_user.clear(); }
            Ev::QrUser(u) => { log(&format!("QR scanned by {u}")); self.qr_user = u; }
        }
    }

    fn save_token(&self) {
        // shortcut: token is stored in plain text; move to the OS keyring if this ever ships to others.
        if let (Some(p), Some(t)) = (token_path(), &self.token) {
            let _ = std::fs::create_dir_all(p.parent().unwrap()).and_then(|_| std::fs::write(&p, t));
        }
    }

    fn open_channel(&mut self, id: String) {
        if !self.msgs.contains_key(&id) {
            self.msgs.insert(id.clone(), Vec::new());
            discord::fetch_history(self.token.clone().unwrap(), id.clone(), self.tx.clone(), self.ctx.clone());
        }
        self.channel = Some(id);
    }

    fn login_ui(&mut self, ui: &mut egui::Ui) {
        let enter = |ui: &egui::Ui, r: &egui::Response| r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        CentralPanel::default().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() / 8.0);
                ui.image((self.logo.id(), Vec2::splat(88.0)));
                ui.heading("Dancord");
                ui.add_space(16.0);
            });
            ui.columns(2, |cols| {
                cols[0].vertical_centered(|ui| {
                    let w = 280.0;
                    if let Some(ticket) = self.mfa_ticket.clone() {
                        ui.label("Enter the code from your authenticator app:");
                        let r = ui.add(TextEdit::singleline(&mut self.mfa_code).desired_width(w));
                        if (ui.button("Verify").clicked() || enter(ui, &r)) && !self.mfa_code.trim().is_empty() {
                            let code = std::mem::take(&mut self.mfa_code).trim().to_owned();
                            auth::login_mfa(ticket, code, self.tx.clone(), self.ctx.clone());
                            self.status = "Checking code…".into();
                        }
                        if ui.button("Back").clicked() { self.mfa_ticket = None; }
                    } else {
                        ui.label("Email or phone");
                        ui.add(TextEdit::singleline(&mut self.email).desired_width(w));
                        ui.label("Password");
                        let r = ui.add(TextEdit::singleline(&mut self.password).password(true).desired_width(w));
                        if (ui.button("Log in").clicked() || enter(ui, &r)) && !self.email.is_empty() && !self.password.is_empty() {
                            let pw = std::mem::take(&mut self.password);
                            auth::login_email(self.email.trim().to_owned(), pw, self.tx.clone(), self.ctx.clone());
                            self.status = "Logging in…".into();
                        }
                    }
                    ui.add_space(12.0);
                    ui.collapsing("Use a token instead", |ui| {
                        ui.weak("Bot tokens start with \"Bot \"");
                        let r = ui.add(TextEdit::singleline(&mut self.token_input).password(true).desired_width(w));
                        if (ui.button("Log in with token").clicked() || enter(ui, &r)) && !self.token_input.trim().is_empty() {
                            let t = std::mem::take(&mut self.token_input).trim().to_owned();
                            self.login(t);
                        }
                    });
                    ui.add_space(12.0);
                    ui.label(&self.status);
                });
                cols[1].vertical_centered(|ui| match &self.qr {
                    Some((w, dark)) => {
                        draw_qr(ui, *w, dark);
                        ui.add_space(8.0);
                        if self.qr_user.is_empty() { ui.label("Scan with the Discord mobile app"); }
                        else { ui.label(format!("Confirm the login for {} on your phone", self.qr_user)); }
                    }
                    None => { ui.spinner(); ui.label("Getting QR code…"); }
                });
            });
        });
    }

    fn main_ui(&mut self, ui: &mut egui::Ui) {
        let mut open = None;
        Panel::left("guilds").resizable(true).default_size(170.0).show(ui, |ui| {
            ScrollArea::vertical().show(ui, |ui| {
                for (i, g) in self.guilds.iter().enumerate() {
                    if ui.selectable_label(self.guild == i, &g.name).clicked() { self.guild = i; }
                }
            });
        });
        Panel::left("channels").resizable(true).default_size(200.0).show(ui, |ui| {
            if let Some(g) = self.guilds.get(self.guild) {
                ui.strong(&g.name);
                ui.separator();
                ScrollArea::vertical().show(ui, |ui| {
                    for c in &g.channels {
                        if ui.selectable_label(self.channel.as_ref() == Some(&c.id), &c.name).clicked() { open = Some(c.id.clone()); }
                    }
                });
            }
        });
        if let Some(id) = open { self.open_channel(id); }

        Panel::bottom("input").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.weak(format!("{}  {}", self.me, self.status));
            });
            let Some(ch) = self.channel.clone() else { return };
            let r = ui.add(TextEdit::singleline(&mut self.input).hint_text("Message").desired_width(f32::INFINITY));
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                let text = std::mem::take(&mut self.input);
                if !text.trim().is_empty() {
                    discord::send_message(self.token.clone().unwrap(), ch, text, self.tx.clone(), self.ctx.clone());
                }
                r.request_focus();
            }
        });
        CentralPanel::default().show(ui, |ui| {
            let Some(list) = self.channel.as_ref().and_then(|c| self.msgs.get(c)) else {
                ui.centered_and_justified(|ui| ui.weak("Pick a channel"));
                return;
            };
            ScrollArea::vertical().stick_to_bottom(true).auto_shrink(false).show(ui, |ui| {
                for m in list {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&m.author).strong());
                        ui.weak(&m.time);
                    });
                    if !m.content.is_empty() { ui.label(&m.content); }
                    for (name, url) in &m.attachments { ui.hyperlink_to(name, url); }
                    ui.add_space(6.0);
                }
            });
        });
    }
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
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(ev) = self.rx.try_recv() { self.handle(ev); }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.token.is_some() { self.main_ui(ui) } else { self.login_ui(ui) }
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title("Dancord").with_inner_size([1100.0, 700.0])
            .with_icon(egui::IconData { rgba: logo::logo_rgba(64), width: 64, height: 64 }),
        ..Default::default()
    };
    eframe::run_native("Dancord", options, Box::new(|cc| Ok(Box::new(App::new(cc.egui_ctx.clone())))))
}
