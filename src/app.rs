//! egui front-end (rendered through wgpu).

use std::sync::{Arc, Mutex};

use eframe::egui::{self, Color32, RichText};
use tokio::sync::mpsc::UnboundedSender;

use crate::client::format_time;
use crate::config::{ChatOutputMode, Config};
use crate::trust::is_url;
use crate::view::{Cmd, ItemState, LogKind, UpdateState, View};

const ORANGE: Color32 = Color32::from_rgb(230, 140, 30);
const RED: Color32 = Color32::from_rgb(220, 70, 70);
const GREEN: Color32 = Color32::from_rgb(80, 180, 90);
const GREY: Color32 = Color32::from_gray(140);

fn status_dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, color);
}

/// What the middle of the window shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Chat,
    Settings,
}

pub struct App {
    view: Arc<Mutex<View>>,
    tab: Tab,
    cmds: UnboundedSender<Cmd>,
    host: String,
    port: String,
    name: String,
    room: String,
    password: String,
    join_room: String,
    chat: String,
    add_url: String,
    trusted_text: String,
    trusted_only: bool,
    media_dirs_text: String,
    show_password: bool,
    selected: Option<usize>,
    last_room: String,
    screenshot_requested: bool,
}

impl App {
    pub fn new(cfg: &Config, view: Arc<Mutex<View>>, cmds: UnboundedSender<Cmd>) -> App {
        App {
            view,
            cmds,
            host: cfg.host.clone(),
            port: cfg.port.to_string(),
            name: cfg.name.clone(),
            room: cfg.room.clone(),
            password: cfg.password.clone(),
            join_room: cfg.room.clone(),
            tab: Tab::Chat,
            chat: String::new(),
            add_url: String::new(),
            trusted_text: String::new(),
            trusted_only: true,
            media_dirs_text: String::new(),
            show_password: false,
            selected: None,
            last_room: String::new(),
            screenshot_requested: false,
        }
    }

    fn send(&self, cmd: Cmd) {
        let _ = self.cmds.send(cmd);
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let view = self.view.lock().unwrap().clone();
        let mut out: Vec<Cmd> = Vec::new();

        if view.room != self.last_room {
            self.last_room = view.room.clone();
            self.join_room = view.room.clone();
        }

        // Files dropped onto the window go into the playlist.
        let dropped: Vec<String> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.as_ref().map(|p| p.to_string_lossy().into_owned()))
                .collect()
        });
        if !dropped.is_empty() {
            out.push(Cmd::AddToPlaylist(dropped));
        }

        egui::Panel::top("connection").show(ui, |ui| {
            ui.add_space(4.0);
            self.connection_bar(ui, &view, &mut out);
            ui.add_space(4.0);
        });
        egui::Panel::right("users")
            .resizable(true)
            .default_size(320.0)
            .show(ui, |ui| {
                self.user_list(ui, &view, &mut out);
            });
        egui::Panel::bottom("playlist")
            .resizable(true)
            .default_size(240.0)
            .show(ui, |ui| {
                self.playlist(ui, &view, &mut out);
            });
        egui::CentralPanel::default().show(ui, |ui| {
            let was = self.tab;
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, Tab::Chat, "💬 Chat");
                ui.selectable_value(&mut self.tab, Tab::Settings, "⚙ Settings");
            });
            if self.tab == Tab::Settings && was != Tab::Settings {
                self.load_lists(&view);
            }
            ui.separator();
            match self.tab {
                Tab::Chat => self.chat_and_log(ui, &view, &mut out),
                Tab::Settings => self.settings_tab(ui, &view, &mut out),
            }
        });

        self.prompt_modal(&ctx, &view, &mut out);
        self.debug_screenshot(&ctx);

        for c in out {
            self.send(c);
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(250));
    }

    fn on_exit(&mut self) {
        self.send(Cmd::Shutdown);
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}

impl App {
    /// `SYNCPLAY_RS_SCREENSHOT=out.ppm` saves one frame after a few seconds
    /// (debugging aid; works without OS screen-recording permission).
    fn debug_screenshot(&mut self, ctx: &egui::Context) {
        let Some(path) = std::env::var_os("SYNCPLAY_RS_SCREENSHOT") else {
            return;
        };
        let delay: f64 = std::env::var("SYNCPLAY_RS_SCREENSHOT_DELAY")
            .ok()
            .and_then(|d| d.parse().ok())
            .unwrap_or(6.0);
        if !self.screenshot_requested && ctx.input(|i| i.time) > delay {
            self.screenshot_requested = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
        }
        let shot = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(img) = shot {
            let [w, h] = img.size;
            let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
            for p in &img.pixels {
                ppm.extend_from_slice(&[p.r(), p.g(), p.b()]);
            }
            let _ = std::fs::write(&path, ppm);
        }
    }

    fn connection_bar(&mut self, ui: &mut egui::Ui, view: &View, out: &mut Vec<Cmd>) {
        ui.horizontal_wrapped(|ui| {
            ui.label("Server");
            ui.add(egui::TextEdit::singleline(&mut self.host).desired_width(140.0));
            ui.label(":");
            ui.add(egui::TextEdit::singleline(&mut self.port).desired_width(48.0));
            ui.label("Name");
            ui.add(egui::TextEdit::singleline(&mut self.name).desired_width(110.0));
            ui.label("Room");
            ui.add(egui::TextEdit::singleline(&mut self.room).desired_width(110.0));
            ui.label("Password");
            ui.add(
                egui::TextEdit::singleline(&mut self.password)
                    .password(!self.show_password)
                    .desired_width(90.0),
            )
            .on_hover_text("Server password (not needed for public syncplay.pl servers)");
            ui.toggle_value(&mut self.show_password, "👁");
            if ui.button("Connect").clicked() {
                match self.port.trim().parse::<u16>() {
                    Ok(port) => out.push(Cmd::Connect {
                        host: self.host.clone(),
                        port,
                        name: self.name.clone(),
                        room: self.room.clone(),
                        password: self.password.clone(),
                    }),
                    Err(_) => {
                        let mut v = self.view.lock().unwrap();
                        v.log.push(crate::view::LogLine {
                            time: chrono::Local::now().format("%H:%M:%S").to_string(),
                            kind: LogKind::Error,
                            text: format!("'{}' is not a valid port number (1-65535).", self.port),
                        });
                        v.log_version += 1;
                    }
                }
            }
            if ui.button("Reconnect").clicked() {
                out.push(Cmd::Reconnect);
            }
        });
        ui.horizontal_wrapped(|ui| {
            status_dot(ui, if view.connected { GREEN } else { RED });
            ui.label(&view.status);
            if view.connected {
                match &view.tls {
                    Some(v) => ui
                        .label(RichText::new(v).color(GREEN))
                        .on_hover_text("Connection is encrypted"),
                    None => ui
                        .label(RichText::new("unencrypted").color(ORANGE))
                        .on_hover_text("This server doesn't support TLS"),
                };
                ui.label(format!("as {} on {}", view.username, view.server));
            }
            ui.separator();
            ui.label("Room:");
            let r = ui.add(egui::TextEdit::singleline(&mut self.join_room).desired_width(140.0));
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.button("Join").clicked() || enter {
                out.push(Cmd::JoinRoom(self.join_room.clone()));
            }
            ui.separator();
            if view.player_starting {
                ui.spinner();
                ui.label("Starting mpv…");
            } else if view.player_running {
                status_dot(ui, GREEN);
                ui.label("mpv running");
            } else {
                ui.label(RichText::new("mpv not running").color(RED));
                if ui.button("Restart mpv").clicked() {
                    out.push(Cmd::RestartPlayer);
                }
            }
            ui.separator();
            self.update_controls(ui, &view.update, out);
        });
    }

    fn update_controls(&mut self, ui: &mut egui::Ui, state: &UpdateState, out: &mut Vec<Cmd>) {
        let check = |ui: &mut egui::Ui, out: &mut Vec<Cmd>| {
            if ui
                .button("Check for updates")
                .on_hover_text(format!(
                    "You have syncplay-rs {}",
                    env!("CARGO_PKG_VERSION")
                ))
                .clicked()
            {
                out.push(Cmd::CheckForUpdates);
            }
        };
        match state {
            UpdateState::Idle => check(ui, out),
            UpdateState::UpToDate => {
                check(ui, out);
                ui.label(RichText::new("✔ up to date").color(GREEN));
            }
            UpdateState::Failed(why) => {
                check(ui, out);
                ui.label(RichText::new("⚠ update failed").color(RED))
                    .on_hover_text(why);
            }
            UpdateState::Checking => {
                ui.spinner();
                ui.label("Checking for updates…");
            }
            UpdateState::Available {
                version,
                blocked: None,
            } => {
                let text = RichText::new(format!("⬆ Update to {version}")).color(GREEN);
                if ui
                    .button(text)
                    .on_hover_text(format!(
                        "Download syncplay-rs {version} from GitHub and install it over this copy ({}). It starts the next time you open syncplay-rs.",
                        env!("CARGO_PKG_VERSION")
                    ))
                    .clicked()
                {
                    out.push(Cmd::InstallUpdate);
                }
            }
            UpdateState::Available {
                version,
                blocked: Some(why),
            } => {
                ui.label(RichText::new(format!("⬆ {version} is out")).color(ORANGE))
                    .on_hover_text(format!("This copy can't update itself: {why}."));
            }
            UpdateState::Installing(version) => {
                ui.spinner();
                ui.label(format!("Installing {version}…"));
            }
            UpdateState::Installed(version) => {
                ui.label(RichText::new(format!("✔ Updated to {version}")).color(GREEN))
                    .on_hover_text("Restart syncplay-rs to use the new version.");
            }
        }
    }

    fn user_list(&mut self, ui: &mut egui::Ui, view: &View, out: &mut Vec<Cmd>) {
        ui.heading("Users");
        ui.label(
            RichText::new("Double-click a user's file to open it; another room to join it.")
                .small()
                .color(GREY),
        );
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let mut last_room: Option<&str> = None;
                for u in &view.users {
                    if last_room != Some(u.room.as_str()) {
                        last_room = Some(u.room.as_str());
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            let mine = u.room == view.room;
                            ui.label(
                                RichText::new(format!("🏠 {}", u.room))
                                    .strong()
                                    .color(if mine { GREEN } else { GREY }),
                            );
                            if !mine && ui.small_button("Join").clicked() {
                                out.push(Cmd::JoinRoom(u.room.clone()));
                            }
                        });
                    }
                    ui.horizontal(|ui| {
                        let (mark, color, tip) = match u.ready {
                            Some(true) => ("✔", GREEN, "ready"),
                            Some(false) => ("✖", RED, "not ready"),
                            None => ("?", GREY, "readiness unknown"),
                        };
                        ui.label(RichText::new(mark).color(color))
                            .on_hover_text(tip);
                        let mut name = RichText::new(&u.name);
                        if u.is_me {
                            name = name.strong();
                        }
                        ui.label(name);
                        if u.controller {
                            ui.label("★").on_hover_text("room operator");
                        }
                    });
                    if let Some(f) = &u.file {
                        let mut text = RichText::new(format!(
                            "    {}{}",
                            f,
                            u.duration
                                .map(|d| format!(" ({})", format_time(d)))
                                .unwrap_or_default()
                        ))
                        .small();
                        if u.differs {
                            text = text.color(RED);
                        }
                        let r = ui.add(
                            egui::Label::new(text)
                                .sense(egui::Sense::click())
                                .truncate(),
                        );
                        let r = if u.differs {
                            r.on_hover_text("Different from the file you are playing")
                        } else {
                            r.on_hover_text(f)
                        };
                        if r.double_clicked() && !u.is_me {
                            out.push(Cmd::ActivateUserFile(u.name.clone()));
                        }
                    } else if u.room != view.room && !u.is_me {
                        let r = ui.add(
                            egui::Label::new(RichText::new("    (no file)").small().color(GREY))
                                .sense(egui::Sense::click()),
                        );
                        if r.double_clicked() {
                            out.push(Cmd::JoinRoom(u.room.clone()));
                        }
                    }
                }
            });
    }

    fn playlist(&mut self, ui: &mut egui::Ui, view: &View, out: &mut Vec<Cmd>) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.heading("Shared playlist");
            if !view.shared_playlists {
                ui.label(RichText::new("(shared playlists off)").color(ORANGE));
            }
            ui.label(
                RichText::new("double-click to play · right-click for options · drop files here")
                    .small()
                    .color(GREY),
            );
        });
        ui.horizontal(|ui| {
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.add_url)
                    .hint_text("Paste a URL (or a file path) to add…")
                    .desired_width(ui.available_width() - 170.0),
            );
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (ui.button("Add").clicked() || enter) && !self.add_url.trim().is_empty() {
                let items = self.add_url.lines().map(str::to_string).collect();
                out.push(Cmd::AddToPlaylist(items));
                self.add_url.clear();
            }
            if ui.button("Add files…").clicked()
                && let Some(files) = rfd::FileDialog::new()
                    .set_title("Add files to playlist")
                    .pick_files()
            {
                out.push(Cmd::AddToPlaylist(
                    files
                        .into_iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect(),
                ));
            }
        });
        ui.separator();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            if view.playlist.is_empty() {
                ui.label(RichText::new("Playlist is empty.").color(GREY));
            }
            let len = view.playlist.len();
            for (i, item) in view.playlist.iter().enumerate() {
                let marker = if item.current { "▶ " } else { "    " };
                let (icon, color, tip) = match &item.state {
                    ItemState::Ok => ("", None, if is_url(&item.name) { "Trusted URL".to_string() } else { "Found on disk".to_string() }),
                    ItemState::Untrusted(d) => (
                        "🛡 ",
                        Some(ORANGE),
                        format!("'{d}' is not a trusted domain, so this won't open automatically when someone selects it.\nDouble-click to be asked whether to trust it."),
                    ),
                    ItemState::Blocked(why) => ("⚠ ", Some(RED), format!("Can't be played: {why}")),
                };
                let cc = if item.extras.is_some() { "[CC] " } else { "" };
                let tip = match &item.extras {
                    Some(extras) => format!("{tip}\n{extras}"),
                    None => tip,
                };
                let mut text = RichText::new(format!("{marker}{icon}{cc}{}", item.name));
                if let Some(c) = color {
                    text = text.color(c);
                }
                if item.playing {
                    text = text.strong();
                }
                let r = ui.selectable_label(self.selected == Some(i), text).on_hover_text(tip);
                if r.clicked() {
                    self.selected = Some(i);
                }
                if r.double_clicked() {
                    out.push(Cmd::ActivatePlaylist(i));
                }
                r.context_menu(|ui| {
                    if ui.button("▶ Play").clicked() {
                        out.push(Cmd::ActivatePlaylist(i));
                        ui.close();
                    }
                    if let ItemState::Untrusted(d) = &item.state
                        && ui.button(format!("🛡 Trust domain '{d}'")).clicked() {
                            out.push(Cmd::TrustDomain(d.clone()));
                            ui.close();
                        }
                    if ui.button("📋 Copy").clicked() {
                        ui.ctx().copy_text(item.name.clone());
                        ui.close();
                    }
                    ui.separator();
                    if ui.add_enabled(i > 0, egui::Button::new("⬆ Move up")).clicked() {
                        out.push(Cmd::MovePlaylistItem { from: i, to: i - 1 });
                        ui.close();
                    }
                    if ui.add_enabled(i + 1 < len, egui::Button::new("⬇ Move down")).clicked() {
                        out.push(Cmd::MovePlaylistItem { from: i, to: i + 1 });
                        ui.close();
                    }
                    if ui.button("🗑 Remove").clicked() {
                        out.push(Cmd::RemoveFromPlaylist(i));
                        ui.close();
                    }
                });
            }
        });
        if let Some(sel) = self.selected
            && sel < view.playlist.len()
            && ui.input(|i| i.key_pressed(egui::Key::Delete))
            && !ui.ctx().egui_wants_keyboard_input()
        {
            out.push(Cmd::RemoveFromPlaylist(sel));
            self.selected = None;
        }
    }

    fn chat_and_log(&mut self, ui: &mut egui::Ui, view: &View, out: &mut Vec<Cmd>) {
        ui.horizontal(|ui| {
            let mut ready = view.ready == Some(true);
            if ui.checkbox(&mut ready, "I'm ready to watch").changed() {
                out.push(Cmd::SetReady(ready));
            }
            ui.separator();
            let mut autoplay = view.autoplay;
            let mut threshold = view.autoplay_threshold;
            let a = ui.checkbox(&mut autoplay, "Autoplay when all ready, min users:");
            let t = ui.add(egui::DragValue::new(&mut threshold).range(1..=50));
            if a.changed() || t.changed() {
                out.push(Cmd::SetAutoplay(autoplay, threshold));
            }
            if !view.can_control {
                ui.label(RichText::new("(managed room: you're not an operator)").color(ORANGE));
            }
        });
        if let Some(np) = &view.now_playing {
            ui.label(
                RichText::new(format!(
                    "{} {} · {np}",
                    if view.paused { "⏸" } else { "▶" },
                    format_time(view.position)
                ))
                .small()
                .color(GREY),
            );
        }
        ui.separator();
        let input_height = 30.0;
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .max_height(ui.available_height() - input_height)
            .show(ui, |ui| {
                for line in &view.log {
                    let (prefix, color) = match &line.kind {
                        LogKind::Info => (String::new(), None),
                        LogKind::Warning => ("⚠ ".to_string(), Some(ORANGE)),
                        LogKind::Error => ("✖ ".to_string(), Some(RED)),
                        LogKind::Chat(from) => {
                            (format!("<{from}> "), Some(ui.visuals().strong_text_color()))
                        }
                        LogKind::Motd => (String::new(), Some(GREY)),
                    };
                    let mut text = RichText::new(format!("[{}] {prefix}{}", line.time, line.text));
                    if let Some(c) = color {
                        text = text.color(c);
                    }
                    ui.add(egui::Label::new(text).wrap().selectable(true));
                }
            });
        ui.horizontal(|ui| {
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.chat)
                    .hint_text("Chat…")
                    .desired_width(ui.available_width() - 60.0),
            );
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (ui.button("Send").clicked() || enter) && !self.chat.trim().is_empty() {
                out.push(Cmd::Chat(std::mem::take(&mut self.chat)));
                r.request_focus();
            }
        });
    }

    /// The Settings tab. The chat and update options apply (and are saved)
    /// as soon as they're changed; the two lists have their own Save buttons.
    fn settings_tab(&mut self, ui: &mut egui::Ui, view: &View, out: &mut Vec<Cmd>) {
        let mut s = view.settings;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.heading("Chat in mpv");
                ui.checkbox(&mut s.chat_input, "Press Enter in mpv to chat");
                ui.checkbox(&mut s.chat_output, "Show chat in its own display in mpv")
                    .on_hover_text("When off, chat messages still show in mpv, as plain on-screen text");
                ui.add_enabled_ui(s.chat_output, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Style:");
                        ui.radio_value(&mut s.chat_mode, ChatOutputMode::Chatroom, "Chatroom")
                            .on_hover_text("A list in the bottom-left corner that fades out");
                        ui.radio_value(&mut s.chat_mode, ChatOutputMode::Scrolling, "Scrolling")
                            .on_hover_text("Each message slides across the top of the video");
                    });
                });

                ui.add_space(10.0);
                ui.heading("Updates");
                ui.checkbox(&mut s.check_for_updates, "Check for updates at startup");

                ui.add_space(10.0);
                ui.heading("Trusted domains");
                ui.label("URLs on these sites play without asking. One per line: 'domain.com', '*.domain.com' or 'domain.com/path'. 'www.' is implied.");
                ui.checkbox(&mut self.trusted_only, "Only switch automatically to URLs on trusted domains");
                ui.add(
                    egui::TextEdit::multiline(&mut self.trusted_text)
                        .desired_rows(5)
                        .desired_width(f32::INFINITY),
                );
                ui.horizontal(|ui| {
                    if ui.button("Save").clicked() {
                        out.push(Cmd::SetTrustedDomains(
                            self.trusted_text.lines().map(str::to_string).collect(),
                            self.trusted_only,
                        ));
                    }
                    if ui.button("Undo changes").clicked() {
                        self.load_lists(view);
                    }
                });

                ui.add_space(10.0);
                ui.heading("Media directories");
                ui.label("Folders (searched recursively) where playlist files added by others are looked up by filename. One per line.");
                ui.add(
                    egui::TextEdit::multiline(&mut self.media_dirs_text)
                        .desired_rows(4)
                        .desired_width(f32::INFINITY),
                );
                ui.horizontal(|ui| {
                    if ui.button("Add folder…").clicked()
                        && let Some(dirs) = rfd::FileDialog::new()
                            .set_title("Add media directory")
                            .pick_folders()
                    {
                        for d in dirs {
                            if !self.media_dirs_text.is_empty()
                                && !self.media_dirs_text.ends_with('\n')
                            {
                                self.media_dirs_text.push('\n');
                            }
                            self.media_dirs_text.push_str(&d.to_string_lossy());
                        }
                    }
                    if ui.button("Save").clicked() {
                        out.push(Cmd::SetMediaDirectories(
                            self.media_dirs_text.lines().map(str::to_string).collect(),
                        ));
                    }
                    if ui.button("Undo changes").clicked() {
                        self.load_lists(view);
                    }
                });

                ui.add_space(10.0);
                ui.label(
                    RichText::new("Saved to the same syncplay.ini the official client uses.")
                        .small()
                        .color(GREY),
                );
            });
        if s != view.settings {
            out.push(Cmd::SetSettings(s));
        }
    }

    /// Fills the Settings tab's list editors from the saved settings.
    fn load_lists(&mut self, view: &View) {
        self.trusted_text = view.trusted_domains.join("\n");
        self.trusted_only = view.only_trusted;
        self.media_dirs_text = view.media_dirs.join("\n");
    }

    fn prompt_modal(&mut self, ctx: &egui::Context, view: &View, out: &mut Vec<Cmd>) {
        let Some(p) = view.prompts.front().cloned() else {
            return;
        };
        let mut answered = false;
        let modal = egui::Modal::new(egui::Id::new(("trust-prompt", p.id))).show(ctx, |ui| {
            ui.set_max_width(520.0);
            ui.heading("Untrusted URL");
            ui.add_space(6.0);
            let who = match &p.by {
                None => "You selected".to_string(),
                Some(by) => format!("{by} selected"),
            };
            ui.label(format!("{who}:"));
            ui.add(egui::Label::new(RichText::new(&p.url).monospace()).wrap());
            ui.add_space(4.0);
            ui.label(format!("It wasn't opened because {}.", p.reason));
            if !p.domain.is_empty() {
                ui.label("Opening a URL hands it to mpv/yt-dlp, so only trust sites you're comfortable with.");
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if !p.domain.is_empty() && ui.button(RichText::new(format!("Trust '{}' and play", p.domain)).strong()).clicked() {
                    out.push(Cmd::PromptTrustAndPlay(p.id));
                    answered = true;
                }
                if ui.button("Play just this once").clicked() {
                    out.push(Cmd::PromptPlayOnce(p.id));
                    answered = true;
                }
                if ui.button("Don't play").clicked() {
                    out.push(Cmd::PromptDismiss(p.id));
                    answered = true;
                }
            });
            if view.prompts.len() > 1 {
                ui.label(RichText::new(format!("{} more waiting", view.prompts.len() - 1)).small().color(GREY));
            }
        });
        if !answered && modal.should_close() {
            out.push(Cmd::PromptDismiss(p.id));
            answered = true;
        }
        if answered {
            self.view.lock().unwrap().prompts.retain(|q| q.id != p.id);
        }
    }
}
