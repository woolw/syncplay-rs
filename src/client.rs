//! The Syncplay client core: protocol, playback sync, readiness and the
//! shared playlist. Ported from the official `syncplay/client.py` and
//! `protocols.py` (1.7.6), with one deliberate difference: whenever an
//! entry can't be played, the user is told why, and untrusted URLs produce
//! a prompt instead of a buried error line.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use sha2::Digest;
use tokio::sync::mpsc;

use crate::config::Config;
use crate::media::MediaIndex;
use crate::media_opts::{self, MediaOpts};
use crate::mpv::{self, Mpv, MpvEvent};
use crate::net::{self, NetCmd, NetEvent};
use crate::trust::{self, UrlTrust, is_url};
use crate::update;
use crate::view::{
    Cmd, ItemState, LogKind, LogLine, PlaylistRow, Prompt, Settings, UpdateState, UserRow, View,
};

const PROTOCOL_VERSION: &str = "1.2.255";
const REAL_VERSION: &str = "1.7.6";
const PUBLIC_SERVERS: &[&str] = &[
    "syncplay.pl:8995",
    "syncplay.pl:8996",
    "syncplay.pl:8997",
    "syncplay.pl:8998",
    "syncplay.pl:8999",
];

const SEEK_THRESHOLD: f64 = 1.0;
const SLOWDOWN_RATE: f64 = 0.95;
const SLOWDOWN_RESET_THRESHOLD: f64 = 0.1;
const FASTFORWARD_EXTRA_TIME: f64 = 0.25;
const FASTFORWARD_RESET_THRESHOLD: f64 = 3.0;
const FASTFORWARD_BEHIND_THRESHOLD: f64 = 1.75;
const PROTOCOL_TIMEOUT: f64 = 12.5;
const AUTOPLAY_DELAY: f64 = 3.0;
const LAST_PAUSED_DIFF_THRESHOLD: f64 = 2.0;
const PLAYLIST_LOAD_NEXT_FILE_MINIMUM_LENGTH: f64 = 10.0;
const PLAYLIST_LOAD_NEXT_FILE_TIME_FROM_END_THRESHOLD: f64 = 5.0;
const MPV_NEWFILE_IGNORE_TIME: f64 = 1.0;
const STREAM_ADDITIONAL_IGNORE_TIME: f64 = 10.0;
const DO_NOT_RESET_POSITION_THRESHOLD: f64 = 1.0;
const PING_MOVING_AVERAGE_WEIGHT: f64 = 0.85;
const FALLBACK_MAX_CHAT_MESSAGE_LENGTH: usize = 150;
const MUSIC_FORMATS: &[&str] = &[
    ".mp3", ".m4a", ".m4p", ".wav", ".aiff", ".r", ".ogg", ".flac",
];
const HIDDEN_FILENAME: &str = "**Hidden filename**";
const LOG_LIMIT: usize = 2000;

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn secs_since(t: Option<Instant>) -> Option<f64> {
    t.map(|t| Instant::now().saturating_duration_since(t).as_secs_f64())
}

pub fn format_time(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Some(v) = std::str::from_utf8(&bytes[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn strip_filename(name: &str, strip_url: bool) -> String {
    let mut name = percent_decode(name);
    if strip_url {
        name = percent_decode(name.rsplit('/').next().unwrap_or(&name));
    }
    name.chars()
        .filter(|c| !"-~_.[](): ".contains(*c))
        .collect()
}

fn hash_filename(name: &str, strip_url: bool) -> String {
    let stripped = strip_filename(name, strip_url || is_url(name));
    hex(&sha2::Sha256::digest(stripped.as_bytes()))[..12].to_string()
}

fn hash_filesize(size: u64) -> String {
    hex(&sha2::Sha256::digest(size.to_string().as_bytes()))[..12].to_string()
}

/// The server truncates reported filenames to this many characters.
const SERVER_FILENAME_LIMIT: usize = 250;

fn same_filename(a: &str, b: &str) -> bool {
    if a == HIDDEN_FILENAME || b == HIDDEN_FILENAME {
        return true;
    }
    let (short, long) = if a.chars().count() <= b.chars().count() {
        (a, b)
    } else {
        (b, a)
    };
    if short.chars().count() == SERVER_FILENAME_LIMIT && long.starts_with(short) {
        return true;
    }
    let strip_url = is_url(a) ^ is_url(b);
    let (sa, sb) = (strip_filename(a, strip_url), strip_filename(b, strip_url));
    sa.to_lowercase() == sb.to_lowercase()
        || sa == hash_filename(b, strip_url)
        || hash_filename(a, strip_url) == sb
        || a == b
}

fn meets_min_version(version: &str, min: &str) -> bool {
    let parse = |v: &str| {
        v.split('.')
            .map(|p| p.parse::<u32>().unwrap_or(0))
            .collect::<Vec<_>>()
    };
    parse(version) >= parse(min)
}

fn is_controlled_room(room: &str) -> bool {
    let Some(rest) = room.strip_prefix('+') else {
        return false;
    };
    let Some((_, pw)) = rest.rsplit_once(':') else {
        return false;
    };
    pw.len() == 12 && pw.chars().all(|c| c.is_alphanumeric() || c == '_')
}

fn basename(p: &str) -> String {
    Path::new(p)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string())
}

#[derive(Default)]
struct PingService {
    rtt: f64,
    fd: f64,
    avr_rtt: f64,
}

impl PingService {
    fn receive(&mut self, timestamp: f64, sender_rtt: f64) {
        if timestamp == 0.0 {
            return;
        }
        self.rtt = now_epoch() - timestamp;
        if self.rtt < 0.0 || sender_rtt < 0.0 {
            return;
        }
        if self.avr_rtt == 0.0 {
            self.avr_rtt = self.rtt;
        }
        self.avr_rtt = self.avr_rtt * PING_MOVING_AVERAGE_WEIGHT
            + self.rtt * (1.0 - PING_MOVING_AVERAGE_WEIGHT);
        self.fd = if sender_rtt < self.rtt {
            self.avr_rtt / 2.0 + (self.rtt - sender_rtt)
        } else {
            self.avr_rtt / 2.0
        };
    }
}

#[derive(Clone, Debug)]
struct FileInfo {
    name: String,
    duration: f64,
    size: Value,
}

impl FileInfo {
    fn from_value(v: &Value) -> Option<FileInfo> {
        let name = v.get("name")?.as_str()?.to_string();
        Some(FileInfo {
            name,
            duration: v.get("duration").and_then(Value::as_f64).unwrap_or(0.0),
            size: v.get("size").cloned().unwrap_or(json!(0)),
        })
    }
}

#[derive(Clone, Debug, Default)]
struct User {
    room: String,
    file: Option<FileInfo>,
    ready: Option<bool>,
    controller: bool,
}

impl User {
    fn is_ready_with_file(&self) -> Option<bool> {
        self.file.as_ref()?;
        self.ready
    }
}

struct PendingPrompt {
    url: String,
    domain: String,
    reset_position: bool,
}

pub struct Core {
    cfg: Config,
    view: Arc<Mutex<View>>,
    ctx: eframe::egui::Context,

    net: Option<mpsc::UnboundedSender<NetCmd>>,
    net_gen: u64,
    net_events: mpsc::UnboundedSender<(u64, NetEvent)>,
    connected: bool,
    logged: bool,
    tls: Option<String>,
    status: String,
    last_net_error: Option<String>,

    mpv: Option<Mpv>,
    mpv_gen: u64,
    player_starting: bool,
    reload_after_start: bool,
    /// File/URL from the command line, opened once connected and mpv is up.
    initial_file: Option<String>,
    initial_opts: MediaOpts,
    started_at: Instant,
    /// Per-entry playback options (key: playlist entry name).
    media_opts: HashMap<String, MediaOpts>,
    /// Who shared an entry's options (for the UI); absent = you.
    media_from: HashMap<String, String>,
    /// What each other syncplay-rs user in the room currently shares.
    peers_media: HashMap<String, std::collections::BTreeMap<String, MediaOpts>>,
    /// Users in the room running syncplay-rs (they may share options).
    peers_with_media: HashSet<String>,
    last_advertised: Option<Vec<(String, MediaOpts)>>,
    /// Entry currently loading/loaded and the subtitles already added to it.
    loaded_entry: Option<String>,
    applied_subs: Vec<String>,
    /// Options the current load was started with.
    loaded_opts: MediaOpts,
    /// Entry whose last load failed, so it can be retried if a referrer arrives.
    failed_entry: Option<String>,
    /// A remote switch waiting briefly for that entry's shared options.
    pending_switch: Option<(usize, bool, Option<String>, Instant)>,
    no_defer_entry: Option<String>,
    mpv_events: mpsc::UnboundedSender<(u64, MpvEvent)>,
    update_events: mpsc::UnboundedSender<UpdateEvent>,
    update: UpdateState,
    mpv_paused: bool,
    mpv_position: f64,
    mpv_position_at: Instant,
    mpv_loading: bool,
    file_loaded_at: Option<Instant>,
    last_reset_time: Option<Instant>,
    rewind_check_until: Option<Instant>,

    server_version: String,
    server_features: Map<String, Value>,
    username: String,
    room: String,
    users: HashMap<String, User>,
    my_file: Option<FileInfo>,
    my_file_path: Option<String>,
    my_ready: Option<bool>,
    my_controller: bool,
    control_passwords: HashMap<String, String>,
    last_control_password_attempt: Option<String>,

    ping: PingService,
    client_ignoring: i64,
    server_ignoring: i64,

    last_global_update: Option<Instant>,
    global_position: f64,
    global_paused: bool,
    last_player_update: Option<Instant>,
    player_position: f64,
    player_paused: bool,
    speed_changed: bool,
    behind_first_detected: Option<Instant>,
    last_rewind_time: Option<Instant>,
    last_advance_time: Option<Instant>,
    last_connect_time: Option<Instant>,
    last_updated_file_time: Option<Instant>,
    last_left_time: Option<Instant>,
    last_left_user: String,
    last_paused_on_leave_time: Option<Instant>,
    player_position_before_last_seek: f64,

    autoplay: bool,
    autoplay_threshold: u32,
    autoplay_deadline: Option<Instant>,
    autoplay_last_osd: Option<Instant>,

    playlist: Vec<String>,
    playlist_index: Option<usize>,
    playlist_room: String,
    had_first_playlist_index: bool,
    last_playlist_index_change: Instant,
    queued_index_filename: Option<String>,
    playlist_may_need_restoring: bool,

    media: MediaIndex,
    /// Files this session added/opened: filename -> full path.
    known_paths: HashMap<String, PathBuf>,

    prompts: HashMap<u64, PendingPrompt>,
    next_prompt_id: u64,
    log_buf: Vec<LogLine>,
    log_version: u64,
    shutting_down: bool,
}

/// What the command line asked for at startup.
#[derive(Default, Clone)]
pub struct Startup {
    pub file: Option<String>,
    /// Per-file options for `file` (subtitles, referrer, ...) taken from
    /// the mpv arguments; shared with other syncplay-rs users in the room.
    pub media_opts: MediaOpts,
    pub warnings: Vec<String>,
}

/// Results of the background update check and install.
pub enum UpdateEvent {
    Checked {
        result: Result<Option<String>, String>,
        manual: bool,
    },
    Installed(Result<String, String>),
}

pub async fn run(
    cfg: Config,
    startup: Startup,
    view: Arc<Mutex<View>>,
    ctx: eframe::egui::Context,
    mut cmds: mpsc::UnboundedReceiver<Cmd>,
) {
    let (net_tx, mut net_rx) = mpsc::unbounded_channel();
    let (mpv_tx, mut mpv_rx) = mpsc::unbounded_channel();
    let (update_tx, mut update_rx) = mpsc::unbounded_channel();
    let mut core = Core::new(cfg, view, ctx, net_tx, mpv_tx, update_tx);
    for w in startup.warnings {
        core.warn(w);
    }
    core.initial_file = startup.file;
    core.initial_opts = startup.media_opts;
    core.media.spawn_refresher();
    core.start_player();
    if core.cfg.check_for_updates_automatically {
        core.check_for_updates(false);
    }
    if !core.cfg.name.is_empty() {
        core.connect();
    } else {
        core.log(LogKind::Info, "Enter a username and press Connect.".into());
    }
    core.publish();

    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            cmd = cmds.recv() => match cmd {
                None | Some(Cmd::Shutdown) => {
                    core.shutting_down = true;
                    if let Some(m) = &core.mpv { m.quit(); }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    return;
                }
                Some(cmd) => core.handle_cmd(cmd),
            },
            Some((generation, ev)) = net_rx.recv() => if generation == core.net_gen { core.handle_net(ev) },
            Some((generation, ev)) = mpv_rx.recv() => if generation == core.mpv_gen { core.handle_mpv(ev) },
            Some(ev) = update_rx.recv() => core.handle_update(ev),
            _ = tick.tick() => core.tick(),
        }
        core.publish();
    }
}

impl Core {
    fn new(
        cfg: Config,
        view: Arc<Mutex<View>>,
        ctx: eframe::egui::Context,
        net_events: mpsc::UnboundedSender<(u64, NetEvent)>,
        mpv_events: mpsc::UnboundedSender<(u64, MpvEvent)>,
        update_events: mpsc::UnboundedSender<UpdateEvent>,
    ) -> Core {
        let media = MediaIndex::new(cfg.media_search_directories.clone());
        let mut core = Core {
            username: String::new(),
            room: String::new(),
            cfg,
            view,
            ctx,
            net: None,
            net_gen: 0,
            net_events,
            connected: false,
            logged: false,
            tls: None,
            status: "Not connected".into(),
            last_net_error: None,
            mpv: None,
            mpv_gen: 0,
            player_starting: false,
            reload_after_start: false,
            initial_file: None,
            initial_opts: MediaOpts::default(),
            started_at: Instant::now(),
            media_opts: HashMap::new(),
            media_from: HashMap::new(),
            peers_media: HashMap::new(),
            peers_with_media: HashSet::new(),
            last_advertised: None,
            loaded_entry: None,
            applied_subs: Vec::new(),
            loaded_opts: MediaOpts::default(),
            failed_entry: None,
            pending_switch: None,
            no_defer_entry: None,
            mpv_events,
            update_events,
            update: UpdateState::Idle,
            mpv_paused: true,
            mpv_position: 0.0,
            mpv_position_at: Instant::now(),
            mpv_loading: false,
            file_loaded_at: None,
            last_reset_time: None,
            rewind_check_until: None,
            server_version: "0.0.0".into(),
            server_features: Map::new(),
            users: HashMap::new(),
            my_file: None,
            my_file_path: None,
            my_ready: None,
            my_controller: false,
            control_passwords: HashMap::new(),
            last_control_password_attempt: None,
            ping: PingService::default(),
            client_ignoring: 0,
            server_ignoring: 0,
            last_global_update: None,
            global_position: 0.0,
            global_paused: true,
            last_player_update: None,
            player_position: 0.0,
            player_paused: true,
            speed_changed: false,
            behind_first_detected: None,
            last_rewind_time: None,
            last_advance_time: None,
            last_connect_time: None,
            last_updated_file_time: None,
            last_left_time: None,
            last_left_user: String::new(),
            last_paused_on_leave_time: None,
            player_position_before_last_seek: 0.0,
            autoplay: false,
            autoplay_threshold: 2,
            autoplay_deadline: None,
            autoplay_last_osd: None,
            playlist: Vec::new(),
            playlist_index: None,
            playlist_room: String::new(),
            had_first_playlist_index: false,
            last_playlist_index_change: Instant::now(),
            queued_index_filename: None,
            playlist_may_need_restoring: false,
            media,
            known_paths: HashMap::new(),
            prompts: HashMap::new(),
            next_prompt_id: 1,
            log_buf: Vec::new(),
            log_version: 0,
            shutting_down: false,
        };
        core.set_username(core.cfg.name.clone());
        let room = if core.cfg.room.is_empty() {
            core.username.clone()
        } else {
            core.cfg.room.clone()
        };
        core.set_room(&room);
        core
    }

    // ---------------------------------------------------------------- output

    fn log(&mut self, kind: LogKind, text: String) {
        let osd = match &kind {
            LogKind::Chat(from) => {
                if let Some(mpv) = &self.mpv {
                    mpv.chat(from, &text);
                }
                None
            }
            LogKind::Error | LogKind::Warning => {
                Some(text.lines().next().unwrap_or("").to_string())
            }
            _ => None,
        };
        if let (Some(osd), Some(mpv)) = (osd, &self.mpv) {
            mpv.osd(&osd, 4000);
        }
        self.log_buf.push(LogLine {
            time: chrono::Local::now().format("%H:%M:%S").to_string(),
            kind,
            text,
        });
        self.log_version += 1;
    }

    fn info(&mut self, text: String) {
        self.log(LogKind::Info, text)
    }

    /// Info that is also shown on mpv's OSD.
    fn notify(&mut self, text: String) {
        if let Some(mpv) = &self.mpv {
            mpv.osd(&text, 3000);
        }
        self.info(text)
    }

    fn warn(&mut self, text: String) {
        self.log(LogKind::Warning, text)
    }

    fn error(&mut self, text: String) {
        self.log(LogKind::Error, text)
    }

    fn publish(&mut self) {
        let users = self.user_rows();
        let playlist = self.playlist_rows();
        let can_control = self.can_control();
        let shared = self.shared_playlist_enabled();
        let mut v = self.view.lock().unwrap();
        v.status = self.status.clone();
        v.connected = self.logged;
        v.tls = self.tls.clone();
        v.server = format!("{}:{}", self.cfg.host, self.cfg.port);
        v.username = self.username.clone();
        v.room = self.room.clone();
        v.users = users;
        v.playlist = playlist;
        v.shared_playlists = shared;
        v.ready = self.my_ready;
        v.can_control = can_control;
        v.player_running = self.mpv.is_some();
        v.player_starting = self.player_starting;
        v.now_playing = self.my_file.as_ref().map(|f| f.name.clone());
        v.position = self.get_player_position();
        v.paused = self.get_player_paused();
        v.trusted_domains = self.cfg.trusted_domains.clone();
        v.only_trusted = self.cfg.only_switch_to_trusted_domains;
        v.settings = Settings {
            chat_input: self.cfg.chat_input_enabled,
            chat_output: self.cfg.chat_output_enabled,
            chat_mode: self.cfg.chat_output_mode,
            check_for_updates: self.cfg.check_for_updates_automatically,
        };
        v.media_dirs = self.cfg.media_search_directories.clone();
        v.autoplay = self.autoplay;
        v.autoplay_threshold = self.autoplay_threshold;
        v.update = self.update.clone();
        v.prompts.retain(|p| self.prompts.contains_key(&p.id));
        if !self.log_buf.is_empty() {
            v.log.append(&mut self.log_buf);
            let excess = v.log.len().saturating_sub(LOG_LIMIT);
            v.log.drain(..excess);
            v.log_version = self.log_version;
        }
        drop(v);
        self.ctx.request_repaint();
    }

    fn user_rows(&self) -> Vec<UserRow> {
        let mut rows: Vec<UserRow> = self
            .users
            .iter()
            .map(|(name, u)| UserRow {
                name: name.clone(),
                room: u.room.clone(),
                file: u.file.as_ref().map(|f| f.name.clone()),
                duration: u.file.as_ref().map(|f| f.duration),
                ready: u.ready,
                controller: u.controller,
                is_me: false,
                differs: u.room == self.room
                    && match (&u.file, &self.my_file) {
                        (Some(a), Some(b)) => !same_filename(&a.name, &b.name),
                        _ => false,
                    },
            })
            .collect();
        rows.push(UserRow {
            name: self.username.clone(),
            room: self.room.clone(),
            file: self.my_file.as_ref().map(|f| f.name.clone()),
            duration: self.my_file.as_ref().map(|f| f.duration),
            ready: self.my_ready,
            controller: self.my_controller,
            is_me: true,
            differs: false,
        });
        rows.sort_by(|a, b| {
            (
                a.room != self.room,
                &a.room,
                !a.controller,
                a.name.to_lowercase(),
            )
                .cmp(&(
                    b.room != self.room,
                    &b.room,
                    !b.controller,
                    b.name.to_lowercase(),
                ))
        });
        rows
    }

    fn playlist_rows(&self) -> Vec<PlaylistRow> {
        self.playlist
            .iter()
            .enumerate()
            .map(|(i, name)| PlaylistRow {
                name: name.clone(),
                current: self.playlist_index == Some(i),
                playing: self.my_file.as_ref().is_some_and(|f| &f.name == name),
                extras: self
                    .media_opts
                    .get(name)
                    .filter(|o| !o.is_empty())
                    .map(|o| match self.media_from.get(name) {
                        Some(user) => format!("Shared by {user}: {}", o.describe()),
                        None => format!("You share: {}", o.shareable().describe()),
                    }),
                state: self.item_state(name),
            })
            .collect()
    }

    fn item_state(&self, name: &str) -> ItemState {
        if is_url(name) {
            match self.trust(name) {
                UrlTrust::Trusted => ItemState::Ok,
                t => match t.addable_domain() {
                    Some(d) => ItemState::Untrusted(d.to_string()),
                    None => ItemState::Blocked(t.explain()),
                },
            }
        } else {
            match self.resolve_local(name) {
                Ok(_) => ItemState::Ok,
                Err(why) => ItemState::Blocked(why),
            }
        }
    }

    // ----------------------------------------------------------- connection

    fn connect(&mut self) {
        self.last_net_error = None;
        self.net_gen += 1;
        let generation = self.net_gen;
        let (tx, mut rx) = mpsc::unbounded_channel();
        self.net = Some(net::spawn(self.cfg.host.clone(), self.cfg.port, tx));
        let main = self.net_events.clone();
        tokio::spawn(async move {
            while let Some(e) = rx.recv().await {
                if main.send((generation, e)).is_err() {
                    break;
                }
            }
        });
        self.reset_connection_state();
        self.playlist_may_need_restoring = false;
    }

    fn reset_connection_state(&mut self) {
        self.connected = false;
        self.logged = false;
        self.tls = None;
        self.last_global_update = None;
        self.users.clear();
        self.client_ignoring = 0;
        self.server_ignoring = 0;
    }

    fn send(&self, v: Value) {
        if let Some(n) = &self.net {
            let _ = n.send(NetCmd::Send(v));
        }
    }

    fn send_set(&self, v: Value) {
        self.send(json!({ "Set": v }));
    }

    fn is_public_server(&self) -> bool {
        PUBLIC_SERVERS.contains(&format!("{}:{}", self.cfg.host, self.cfg.port).as_str())
    }

    fn features(&self) -> Value {
        let f = json!({
            "sharedPlaylists": self.shared_playlist_enabled(),
            "chat": true,
            "uiMode": "GUI",
            "featureList": true,
            "readiness": true,
            "managedRooms": true,
            "persistentRooms": true,
            "setOthersReadiness": true,
            // Lets other syncplay-rs clients know we may share media options.
            // Only sent in Hello: the official server crashes on later
            // `Set features` updates, so the options themselves travel with
            // our `file` info instead (see `send_file`).
            "syncplayRs": env!("CARGO_PKG_VERSION"),
        });
        f
    }

    /// Entries whose options we should share, most important first: the
    /// current entry, the next one, then the rest. Skips entries another
    /// syncplay-rs user in the room already shares identically.
    fn media_to_share(&self) -> Vec<(String, MediaOpts)> {
        let mut order: Vec<String> = Vec::new();
        if let Some(i) = self.playlist_index {
            order.extend(self.playlist.get(i).cloned());
            order.extend(self.playlist.get(i + 1).cloned());
        }
        order.extend(self.playlist.iter().cloned());
        order.extend(
            self.media_opts
                .keys()
                .filter(|k| !self.playlist.contains(k))
                .cloned(),
        );
        let mut seen = HashSet::new();
        order
            .into_iter()
            .filter(|e| seen.insert(e.clone()))
            .filter_map(|e| {
                let opts = self.media_opts.get(&e)?.shareable();
                if opts.is_empty() {
                    return None;
                }
                let shared_by_peer = self.peers_media.iter().any(|(user, m)| {
                    self.users.get(user).is_some_and(|u| u.room == self.room)
                        && m.get(&e) == Some(&opts)
                });
                (!shared_by_peer).then_some((e, opts))
            })
            .collect()
    }

    /// Re-sends our features if what we share changed.
    fn advertise_media(&mut self) {
        if !self.logged {
            return;
        }
        let entries = self.media_to_share();
        let entries = if entries.is_empty() {
            None
        } else {
            Some(entries)
        };
        if entries == self.last_advertised {
            return;
        }
        self.last_advertised = entries;
        // Rides along with our file info; sent now if we're playing something,
        // otherwise with the next file update.
        self.send_file();
    }

    /// Reads the options a peer shares in their file info. Returns true if
    /// anything was decoded.
    fn read_peer_media(&mut self, user: &str, file: &Value) -> bool {
        match file
            .get(media_opts::FEATURE_KEY)
            .and_then(Value::as_str)
            .and_then(|p| media_opts::decode(&self.room, p))
        {
            Some(map) => {
                self.peers_media.insert(user.to_string(), map);
                true
            }
            None => false,
        }
    }

    /// Merges options other syncplay-rs users share; called after each user list.
    fn absorb_peer_media(&mut self) {
        let mut learned: Vec<String> = Vec::new();
        for (user, map) in &self.peers_media {
            for (entry, opts) in map {
                if !self.media_opts.contains_key(entry) {
                    self.media_opts.insert(entry.clone(), opts.clone());
                    self.media_from.insert(entry.clone(), user.clone());
                    learned.push(entry.to_string());
                }
            }
        }
        for entry in learned {
            self.on_media_learned(&entry);
        }
        if let Some((index, reset, by, _)) = self.pending_switch.clone() {
            let ready = self
                .playlist
                .get(index)
                .is_some_and(|e| self.media_opts.contains_key(e));
            if ready {
                self.pending_switch = None;
                self.no_defer_entry = self.playlist.get(index).cloned();
                self.switch_to_new_playlist_index(index, reset, by);
            }
        }
        self.advertise_media();
    }

    /// Options for `entry` just arrived: top up the file that's playing.
    fn on_media_learned(&mut self, entry: &str) {
        let Some(opts) = self.media_opts.get(entry).cloned() else {
            return;
        };
        if self.failed_entry.as_deref() == Some(entry) && opts.referrer.is_some() {
            self.failed_entry = None;
            self.info(format!(
                "Retrying '{entry}' with the referrer shared by {}.",
                self.media_from.get(entry).cloned().unwrap_or_default()
            ));
            self.open_file(entry, true);
            return;
        }
        if self.loaded_entry.as_deref() == Some(entry) && self.file_loaded_at.is_some() {
            self.add_missing_subs(entry, &opts);
        }
    }

    fn add_missing_subs(&mut self, entry: &str, opts: &MediaOpts) {
        let Some(mpv) = self.mpv.clone() else { return };
        let new: Vec<String> = opts
            .subs
            .iter()
            .filter(|s| !self.applied_subs.contains(s))
            .cloned()
            .collect();
        if new.is_empty() {
            return;
        }
        let first = self.applied_subs.is_empty();
        for (i, sub) in new.iter().enumerate() {
            mpv.sub_add(sub, first && i == 0);
        }
        self.applied_subs.extend(new.iter().cloned());
        let from = self
            .media_from
            .get(entry)
            .map(|u| format!(" shared by {u}"))
            .unwrap_or_default();
        self.info(format!("Added {} subtitle track(s){from}.", new.len()));
    }

    fn send_hello(&mut self) {
        let mut hello = json!({
            "username": self.username,
            "room": { "name": self.room },
            "version": PROTOCOL_VERSION,
            "realversion": REAL_VERSION,
            "features": self.features(),
        });
        if !self.cfg.password.is_empty() && !self.is_public_server() {
            hello["password"] = json!(hex(&md5::Md5::digest(self.cfg.password.as_bytes())));
        }
        self.send(json!({ "Hello": hello }));
    }

    fn handle_net(&mut self, ev: NetEvent) {
        match ev {
            NetEvent::Status(s) => {
                // While retrying, keep the countdown in the status bar only.
                let retry_noise = s.starts_with("Reconnecting")
                    || (self.last_net_error.is_some() && !s.starts_with("Reached"));
                self.status = s.clone();
                if !retry_noise {
                    self.info(s);
                }
            }
            NetEvent::Warning(w) => self.warn(w),
            NetEvent::Error(e) => {
                if self.last_net_error.as_deref() != Some(e.as_str()) {
                    self.error(format!("{e} (will keep retrying)"));
                }
                self.last_net_error = Some(e);
            }
            NetEvent::Connected { tls } => {
                self.connected = true;
                self.last_net_error = None;
                self.last_global_update = Some(Instant::now());
                self.had_first_playlist_index = false;
                if let Some(v) = &tls {
                    self.info(format!("Secure connection established ({v})"))
                }
                self.tls = tls;
                self.send_hello();
            }
            NetEvent::Message(v) => self.handle_message(v),
            NetEvent::Disconnected(reason) => {
                let was_logged = self.logged;
                self.reset_connection_state();
                self.playlist_may_need_restoring = true;
                self.status = "Disconnected".into();
                if was_logged {
                    self.on_disconnect();
                }
                self.warn(format!("Disconnected from server: {reason}"));
            }
        }
    }

    fn handle_message(&mut self, msg: Value) {
        let Some(obj) = msg.as_object() else { return };
        for (command, body) in obj {
            match command.as_str() {
                "Hello" => self.handle_hello(body),
                "Set" => self.handle_set(body),
                "List" => self.handle_list(body),
                "State" => self.handle_state(body),
                "Error" => self.handle_error(body),
                "Chat" => {
                    let user = body["username"].as_str().unwrap_or("?").to_string();
                    let text = body["message"].as_str().unwrap_or("").to_string();
                    self.log(LogKind::Chat(user), text);
                }
                "TLS" => {}
                other => self.warn(format!(
                    "Server sent an unknown command '{other}', ignoring it"
                )),
            }
        }
    }

    fn handle_hello(&mut self, hello: &Value) {
        let username = hello["username"].as_str();
        let room = hello["room"]["name"].as_str();
        let version = hello["realversion"].as_str().or(hello["version"].as_str());
        let (Some(username), Some(room), Some(version)) = (username, room, version) else {
            self.error(format!("Server sent an invalid Hello: {hello}"));
            return;
        };
        if username != self.username {
            self.warn(format!(
                "The server renamed you to '{username}' (the name '{}' is probably already taken)",
                self.username
            ));
        }
        self.username = username.to_string();
        self.set_room(room);
        self.logged = true;
        self.status = "Connected".into();
        let persistent = hello["features"]["persistentRooms"]
            .as_bool()
            .unwrap_or(false);
        let mut motd = hello["motd"].as_str().unwrap_or("").trim().to_string();
        if persistent {
            let notice = "NOTICE: This server uses persistent rooms; playlist info is stored between sessions.";
            motd = if motd.is_empty() {
                notice.into()
            } else {
                format!("{notice}\n\n{motd}")
            };
        }
        if !motd.is_empty() {
            self.log(LogKind::Motd, motd);
        }
        self.info(format!(
            "Connected to {}:{} as '{}' in room '{}'",
            self.cfg.host, self.cfg.port, self.username, self.room
        ));
        self.last_connect_time = Some(Instant::now());
        let ready = self.my_ready.unwrap_or(self.cfg.ready_at_start);
        self.send_set(json!({ "ready": { "isReady": ready, "manuallyInitiated": false } }));
        self.re_identify_as_controller();
        self.send_file();
        self.send(json!({ "List": null }));
        self.set_server_version(version, hello.get("features"));
    }

    fn set_server_version(&mut self, version: &str, features: Option<&Value>) {
        self.server_version = version.to_string();
        let v = version;
        let mut f = Map::new();
        f.insert("featureList".into(), json!(meets_min_version(v, "1.5.0")));
        f.insert(
            "sharedPlaylists".into(),
            json!(meets_min_version(v, "1.4.0")),
        );
        f.insert("chat".into(), json!(meets_min_version(v, "1.5.0")));
        f.insert("readiness".into(), json!(meets_min_version(v, "1.3.0")));
        f.insert("managedRooms".into(), json!(meets_min_version(v, "1.3.0")));
        f.insert("persistentRooms".into(), json!(false));
        f.insert(
            "maxChatMessageLength".into(),
            json!(FALLBACK_MAX_CHAT_MESSAGE_LENGTH),
        );
        f.insert(
            "setOthersReadiness".into(),
            json!(meets_min_version(v, "1.7.2")),
        );
        if let Some(Value::Object(extra)) = features {
            for (k, val) in extra {
                f.insert(k.clone(), val.clone());
            }
        }
        self.server_features = f;
        if !meets_min_version(v, "1.4.0") {
            self.error(format!(
                "Shared playlists are not supported: the server runs Syncplay {v} (needs 1.4.0+)."
            ));
        } else if !self.server_feature("sharedPlaylists") {
            self.error(
                "The server has shared playlists disabled; the playlist will not be synced.".into(),
            );
        }
    }

    fn server_feature(&self, name: &str) -> bool {
        self.server_features
            .get(name)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    fn handle_error(&mut self, body: &Value) {
        let message = body["message"]
            .as_str()
            .unwrap_or("unknown error")
            .to_string();
        if message.contains("startTLS") && !self.logged {
            return;
        }
        self.error(format!("Server error: {message}"));
        if let Some(n) = &self.net {
            let _ = n.send(NetCmd::Hold);
        }
    }

    fn handle_set(&mut self, set: &Value) {
        let Some(obj) = set.as_object() else { return };
        for (command, values) in obj {
            match command.as_str() {
                "room" => {
                    if let Some(name) = values["name"].as_str() {
                        self.set_room(name);
                    }
                }
                "user" => self.handle_set_user(values),
                "controllerAuth" => {
                    let user = values["user"].as_str().unwrap_or("").to_string();
                    let room = values["room"].as_str().unwrap_or("").to_string();
                    if values["success"].as_bool().unwrap_or(false) {
                        self.set_user_as_controller(&user);
                        if room == self.room {
                            self.notify(format!("{user} authenticated as a room operator"));
                            if user == self.username
                                && let Some(pw) = self.last_control_password_attempt.clone()
                            {
                                self.control_passwords.insert(room, pw);
                            }
                        }
                    } else if user == self.username {
                        self.error(format!(
                            "{user} failed to identify as a room operator (wrong password?)"
                        ));
                    }
                }
                "newControlledRoom" => {
                    let room = values["roomName"].as_str().unwrap_or("").to_string();
                    let pw = values["password"].as_str().unwrap_or("").to_string();
                    self.info(format!("Created managed room '{room}' with password '{pw}'. Join it later as {room}:{pw}"));
                    self.set_room(&room);
                    self.send_room();
                    self.identify_as_controller(&pw);
                }
                "ready" => {
                    let user = values["username"].as_str().unwrap_or("").to_string();
                    let is_ready = values["isReady"].as_bool();
                    let set_by = values["setBy"].as_str().map(str::to_string);
                    if user == self.username {
                        self.my_ready = is_ready;
                    } else if let Some(u) = self.users.get_mut(&user) {
                        u.ready = is_ready;
                    }
                    if let Some(by) = set_by {
                        let state = if is_ready == Some(true) {
                            "ready"
                        } else {
                            "not ready"
                        };
                        self.notify(format!("{user} was set as {state} by {by}"));
                    }
                    self.autoplay_check();
                }
                "playlistIndex" => {
                    let user = values["user"].as_str().map(str::to_string);
                    let index = values["index"].as_u64().map(|i| i as usize);
                    let reset = self.had_first_playlist_index;
                    self.had_first_playlist_index = true;
                    if let Some(index) = index {
                        self.change_to_playlist_index(index, Some(user.unwrap_or_default()), reset);
                    }
                    self.advertise_media();
                }
                "playlistChange" => {
                    let files: Vec<String> = values["files"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|f| f.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    let user = values["user"]
                        .as_str()
                        .filter(|u| !u.is_empty())
                        .map(str::to_string);
                    self.change_playlist(files, user, false, true);
                }
                "features" => {}
                _ => {}
            }
        }
    }

    fn handle_set_user(&mut self, users: &Value) {
        let Some(users) = users.as_object() else {
            return;
        };
        let mut media_changed = false;
        for (name, settings) in users {
            let room = settings["room"]["name"].as_str().map(str::to_string);
            let file = settings.get("file").and_then(FileInfo::from_value);
            if name != &self.username
                && room.as_deref().unwrap_or("") == self.room
                && let Some(f) = settings.get("file")
            {
                media_changed |= self.read_peer_media(name, f);
                // Whoever made a pending selection just loaded it: their
                // options (if any) are in this update, so stop waiting.
                let resolves = match (&self.pending_switch, &file) {
                    (Some((index, _, Some(by), _)), Some(fi)) => {
                        by == name
                            && self
                                .playlist
                                .get(*index)
                                .is_some_and(|e| same_filename(e, &fi.name))
                    }
                    _ => false,
                };
                if resolves && let Some((index, reset, by, _)) = self.pending_switch.take() {
                    self.no_defer_entry = self.playlist.get(index).cloned();
                    self.absorb_peer_media();
                    self.switch_to_new_playlist_index(index, reset, by);
                }
            }
            if let Some(event) = settings.get("event") {
                if event.get("joined").is_some() {
                    if name != &self.username {
                        let room = room.clone().unwrap_or_default();
                        if room == self.room && event["features"].get("syncplayRs").is_some() {
                            self.peers_with_media.insert(name.clone());
                        }
                        if room == self.room {
                            self.notify(format!("{name} has joined the room"));
                        } else {
                            self.info(format!("{name} has joined the server (room '{room}')"));
                        }
                        self.users.insert(
                            name.clone(),
                            User {
                                room,
                                file,
                                ..Default::default()
                            },
                        );
                    }
                } else if event.get("left").is_some() {
                    let in_my_room = self.users.get(name).is_some_and(|u| u.room == self.room);
                    if in_my_room {
                        self.on_disconnect();
                    }
                    self.peers_media.remove(name);
                    self.peers_with_media.remove(name);
                    if self.users.remove(name).is_some() {
                        if in_my_room {
                            self.notify(format!("{name} has left"));
                        } else {
                            self.info(format!("{name} has left"));
                        }
                        self.last_left_time = Some(Instant::now());
                        self.last_left_user = name.clone();
                    }
                }
                continue;
            }
            if name == &self.username {
                continue;
            }
            let my_room = self.room.clone();
            let user = self.users.entry(name.clone()).or_default();
            let old_room = user.room.clone();
            let mut messages = Vec::new();
            if let Some(room) = room
                && room != user.room
            {
                user.controller = false;
                if room == my_room {
                    messages.push(format!("{name} has joined the room"));
                } else if old_room == my_room {
                    messages.push(format!("{name} has moved to room '{room}'"));
                }
                user.room = room;
            }
            if let Some(file) = file {
                let changed = user.file.as_ref().is_none_or(|f| f.name != file.name);
                if changed && user.room == my_room {
                    messages.push(format!(
                        "{name} is playing '{}' ({})",
                        file.name,
                        format_time(file.duration)
                    ));
                }
                user.file = Some(file);
            }
            for m in messages {
                self.notify(m);
            }
            self.check_file_mismatch(name);
        }
        if media_changed {
            self.absorb_peer_media();
        }
    }

    fn check_file_mismatch(&mut self, name: &str) {
        let (Some(u), Some(mine)) = (self.users.get(name), &self.my_file) else {
            return;
        };
        if u.room != self.room {
            return;
        }
        if let Some(f) = &u.file
            && !same_filename(&f.name, &mine.name)
        {
            let msg = format!("The file you are playing appears to be different from {name}'s");
            self.warn(msg);
        }
    }

    fn handle_list(&mut self, list: &Value) {
        self.users.clear();
        self.peers_media.clear();
        self.peers_with_media.clear();
        let Some(rooms) = list.as_object() else {
            return;
        };
        for (room, users) in rooms {
            let Some(users) = users.as_object() else {
                continue;
            };
            for (name, info) in users {
                let file = info.get("file").and_then(FileInfo::from_value);
                let controller = info["controller"].as_bool().unwrap_or(false);
                let ready = info["isReady"].as_bool();
                if name == &self.username {
                    self.my_controller = controller;
                    self.my_ready = ready;
                    continue;
                }
                if room == &self.room {
                    let features = &info["features"];
                    if features.get("syncplayRs").is_some() {
                        self.peers_with_media.insert(name.clone());
                    }
                    if let Some(f) = info.get("file") {
                        self.read_peer_media(name, f);
                    }
                }
                self.users.insert(
                    name.clone(),
                    User {
                        room: room.clone(),
                        file,
                        ready,
                        controller,
                    },
                );
            }
        }
        self.absorb_peer_media();
    }

    fn handle_state(&mut self, state: &Value) {
        if let Some(ignore) = state.get("ignoringOnTheFly") {
            if let Some(s) = ignore.get("server").and_then(Value::as_i64) {
                self.server_ignoring = s;
                self.client_ignoring = 0;
            } else if let Some(c) = ignore.get("client").and_then(Value::as_i64)
                && c == self.client_ignoring
            {
                self.client_ignoring = 0;
            }
        }
        let mut playstate = None;
        if let Some(ps) = state.get("playstate") {
            let position = ps["position"].as_f64().unwrap_or(0.0);
            let paused = ps["paused"].as_bool();
            let do_seek = ps["doSeek"].as_bool().unwrap_or(false);
            let set_by = ps["setBy"].as_str().map(str::to_string);
            playstate = Some((position, paused, do_seek, set_by));
        }
        let mut latency = None;
        let mut message_age = 0.0;
        if let Some(ping) = state.get("ping") {
            latency = ping
                .get("latencyCalculation")
                .cloned()
                .filter(|v| !v.is_null());
            if let Some(ts) = ping.get("clientLatencyCalculation").and_then(Value::as_f64) {
                let sender_rtt = ping["serverRtt"].as_f64().unwrap_or(0.0);
                self.ping.receive(ts, sender_rtt);
            }
            message_age = self.ping.fd;
        }
        if let Some((position, Some(paused), do_seek, set_by)) = playstate
            && self.client_ignoring == 0
        {
            self.update_global_state(position, paused, do_seek, set_by, message_age);
        }
        match self.local_state() {
            Some((pos, paused, seek, change)) => {
                self.send_state(Some(pos), Some(paused), seek, latency, change)
            }
            None => self.send_state(None, None, false, latency, false),
        }
    }

    fn send_state(
        &mut self,
        position: Option<f64>,
        paused: Option<bool>,
        do_seek: bool,
        latency: Option<Value>,
        state_change: bool,
    ) {
        let mut state = Map::new();
        let client_ignore_not_set = self.client_ignoring == 0 || self.server_ignoring != 0;
        if let (Some(position), Some(paused), true) = (position, paused, client_ignore_not_set) {
            let mut ps = json!({ "position": position, "paused": paused });
            if do_seek {
                ps["doSeek"] = json!(true);
            }
            state.insert("playstate".into(), ps);
        }
        let mut ping =
            json!({ "clientLatencyCalculation": now_epoch(), "clientRtt": self.ping.rtt });
        if let Some(l) = latency {
            ping["latencyCalculation"] = l;
        }
        state.insert("ping".into(), ping);
        if state_change {
            self.client_ignoring += 1;
        }
        if self.server_ignoring != 0 || self.client_ignoring != 0 {
            let mut ign = Map::new();
            if self.server_ignoring != 0 {
                ign.insert("server".into(), json!(self.server_ignoring));
                self.server_ignoring = 0;
            }
            if self.client_ignoring != 0 {
                ign.insert("client".into(), json!(self.client_ignoring));
            }
            state.insert("ignoringOnTheFly".into(), Value::Object(ign));
        }
        self.send(json!({ "State": state }));
    }

    // -------------------------------------------------------- player state

    fn get_player_position(&self) -> f64 {
        match self.last_player_update {
            None => {
                if self.last_global_update.is_some() {
                    self.get_global_position()
                } else {
                    0.0
                }
            }
            Some(t) => {
                let mut p = self.player_position;
                if !self.player_paused {
                    p += secs_since(Some(t)).unwrap_or(0.0);
                }
                p
            }
        }
    }

    fn get_player_paused(&self) -> bool {
        match self.last_player_update {
            None => self.last_global_update.is_none() || self.global_paused,
            Some(_) => self.player_paused,
        }
    }

    fn get_global_position(&self) -> f64 {
        match self.last_global_update {
            None => 0.0,
            Some(t) => {
                self.global_position
                    + if self.global_paused {
                        0.0
                    } else {
                        secs_since(Some(t)).unwrap_or(0.0)
                    }
            }
        }
    }

    fn get_global_paused(&self) -> bool {
        self.last_global_update.is_none() || self.global_paused
    }

    fn determine_player_state_change(&self, paused: bool, position: f64) -> (bool, bool) {
        let pause_change = self.get_player_paused() != paused && self.get_global_paused() != paused;
        let player_diff = (self.get_player_position() - position).abs();
        let global_diff = (self.get_global_position() - position).abs();
        (
            pause_change,
            player_diff > SEEK_THRESHOLD && global_diff > SEEK_THRESHOLD,
        )
    }

    fn local_state(&self) -> Option<(f64, bool, bool, bool)> {
        self.last_global_update?;
        let paused = self.get_player_paused();
        let position = if self.cfg.dont_slow_down_with_me {
            self.get_global_position()
        } else {
            self.get_player_position()
        };
        let (pause_change, seeked) = self.determine_player_state_change(paused, position);
        Some((position, paused, seeked, pause_change))
    }

    fn recently_reset(&self) -> bool {
        self.last_reset_time
            .is_some_and(|t| Instant::now() < t + Duration::from_secs_f64(MPV_NEWFILE_IGNORE_TIME))
    }

    fn file_ready(&self) -> bool {
        secs_since(self.file_loaded_at).is_some_and(|s| s > MPV_NEWFILE_IGNORE_TIME)
    }

    fn mpv_calculated_position(&self) -> f64 {
        if self.recently_reset() {
            return 0.0;
        }
        if !self.file_ready() {
            return self.get_global_position();
        }
        let diff = Instant::now()
            .saturating_duration_since(self.mpv_position_at)
            .as_secs_f64();
        if diff > 0.1 && !self.mpv_paused {
            self.mpv_position + diff
        } else {
            self.mpv_position
        }
    }

    fn player_set_paused(&mut self, paused: bool) {
        if self.mpv_paused == paused {
            return;
        }
        if let Some(m) = &self.mpv {
            m.set_paused(paused);
        }
        self.mpv_paused = paused;
        if !paused {
            self.mpv_position_at = Instant::now();
        }
    }

    fn player_seek(&mut self, position: f64) {
        if position < DO_NOT_RESET_POSITION_THRESHOLD && self.recently_reset() {
            return;
        }
        self.mpv_position = position.max(0.0);
        self.mpv_position_at = Instant::now();
        if let Some(m) = &self.mpv {
            m.seek(position);
        }
    }

    fn set_position(&mut self, position: f64) {
        self.set_position_ext(position, false);
    }

    /// `explicit`: a seek someone deliberately made, which must not be
    /// swallowed by the just-rewound guard below.
    fn set_position_ext(&mut self, mut position: f64, explicit: bool) {
        if self.last_player_update.is_some() {
            self.last_player_update = Some(Instant::now());
        }
        if !explicit && secs_since(self.last_rewind_time).is_some_and(|s| s < 1.0) && position > 5.0
        {
            return;
        }
        if explicit {
            self.last_reset_time = None;
            self.rewind_check_until = None;
        }
        if self.mpv.is_some() && self.my_file.is_some() {
            if position < 0.0 {
                position = 0.0;
                let (p, paused) = (self.get_player_position(), self.get_player_paused());
                self.send_state(Some(p), Some(paused), true, None, true);
            }
            self.player_seek(position);
        }
    }

    fn set_paused(&mut self, paused: bool) {
        if self.mpv.is_some() && self.my_file.is_some() {
            if self.last_player_update.is_some() && !paused {
                self.last_player_update = Some(Instant::now());
            }
            self.player_set_paused(paused);
        }
    }

    fn rewind_file(&mut self) {
        self.set_position(0.0);
        self.rewind_check_until = Some(Instant::now() + Duration::from_millis(1600));
    }

    fn recently_rewound(&self) -> bool {
        let Some(mut since) = secs_since(self.last_rewind_time) else {
            return false;
        };
        if let (Some(r), Some(u)) = (self.last_rewind_time, self.last_updated_file_time)
            && u > r
        {
            since += 4.5;
        }
        since < 5.0
    }

    fn recently_advanced(&self) -> bool {
        secs_since(self.last_advance_time).is_some_and(|s| s < AUTOPLAY_DELAY + 5.0)
    }

    fn is_playing_music(&self) -> bool {
        self.my_file.as_ref().is_some_and(|f| {
            let n = f.name.to_lowercase();
            MUSIC_FORMATS.iter().any(|ext| n.ends_with(ext))
        })
    }

    fn tick(&mut self) {
        if self.mpv.is_some() && !self.mpv_loading {
            let paused = if self.file_ready() {
                self.mpv_paused
            } else {
                self.get_global_paused()
            };
            let position = self.mpv_calculated_position();
            self.update_player_status(paused, position);
        }
        if let Some(until) = self.rewind_check_until {
            if Instant::now() > until {
                self.rewind_check_until = None;
            } else if self.mpv_position > 5.0
                && self.my_file.is_some()
                && self.get_global_position() < 5.0
            {
                // Undo a stale position carried over from the previous file, but not
                // a seek the room asked for.
                self.player_seek(0.0);
            }
        }
        if let (Some(t), true) = (self.last_global_update, self.connected)
            && secs_since(Some(t)).unwrap_or(0.0) > PROTOCOL_TIMEOUT
        {
            self.last_global_update = None;
            self.error(
                "Lost connection with the server (no update for 12.5s). Reconnecting…".into(),
            );
            if let Some(n) = &self.net {
                let _ = n.send(NetCmd::Reconnect);
            }
        }
        self.autoplay_tick();
        self.try_initial_load();
        if let Some((index, reset, by, deadline)) = self.pending_switch.clone()
            && Instant::now() >= deadline
        {
            self.pending_switch = None;
            self.no_defer_entry = self.playlist.get(index).cloned();
            self.switch_to_new_playlist_index(index, reset, by);
        }
    }

    /// Opens the command-line file once mpv is up and the room's playlist
    /// has arrived (or after a grace period, e.g. when the server is down).
    fn try_initial_load(&mut self) {
        if self.initial_file.is_none() || self.mpv.is_none() {
            return;
        }
        let grace_over = self.started_at.elapsed() > Duration::from_secs(8);
        let room_known = self.logged && self.had_first_playlist_index;
        if self.net.is_some() && !room_known && !grace_over {
            return;
        }
        let Some(path) = self.initial_file.take() else {
            return;
        };
        let name = if is_url(&path) {
            path.clone()
        } else {
            if !Path::new(&path).is_file() {
                self.error(format!(
                    "Can't open '{path}' from the command line: file doesn't exist."
                ));
                return;
            }
            let name = basename(&path);
            self.known_paths.insert(name.clone(), PathBuf::from(&path));
            name
        };
        let opts = std::mem::take(&mut self.initial_opts);
        if !opts.is_empty() {
            self.media_opts.insert(name.clone(), opts);
            self.media_from.remove(&name);
            // Advertise before the playlist change, so peers fetching the
            // user list in response already see the options.
            self.advertise_media();
        }
        if self.logged && self.shared_playlist_enabled() {
            if !self.playlist.contains(&name) {
                let mut new = self.playlist.clone();
                new.push(name.clone());
                self.change_playlist(new, None, false, false);
            }
        } else if !self.logged {
            self.warn(format!("Not connected yet, so '{name}' is only playing for you; it wasn't added to the shared playlist."));
        }
        // You picked it yourself, so no trust prompt; others still get one.
        self.open_file(&path, true);
    }

    fn update_player_status(&mut self, paused: bool, position: f64) {
        let (mut pause_change, seeked) = self.determine_player_state_change(paused, position);
        self.player_position = position;
        self.player_paused = paused;
        let current_length = self.my_file.as_ref().map(|f| f.duration).unwrap_or(0.0);
        if pause_change
            && paused
            && current_length > PLAYLIST_LOAD_NEXT_FILE_MINIMUM_LENGTH
            && (position - current_length).abs() < PLAYLIST_LOAD_NEXT_FILE_TIME_FROM_END_THRESHOLD
        {
            self.advance_playlist_check();
        } else if pause_change && self.server_feature("readiness") {
            let near_end_after_change = !self.not_just_changed_playlist()
                && (position - current_length).abs()
                    < PLAYLIST_LOAD_NEXT_FILE_TIME_FROM_END_THRESHOLD;
            if current_length == 0.0 || current_length == -1.0 || !near_end_after_change {
                pause_change = self.toggle_ready_from_pause(pause_change, paused);
            }
        }
        if self.last_global_update.is_some() {
            self.last_player_update = Some(Instant::now());
            if (pause_change || seeked) && self.logged {
                if self.recently_rewound() || self.recently_advanced() {
                    let (gp, pp) = (self.global_position, self.get_player_paused());
                    self.send_state(Some(gp), Some(pp), false, None, true);
                    return;
                }
                if seeked {
                    self.player_position_before_last_seek = self.get_global_position();
                }
                let (p, pp) = (self.get_player_position(), self.get_player_paused());
                self.send_state(Some(p), Some(pp), seeked, None, true);
            }
        }
    }

    fn toggle_ready_from_pause(&mut self, mut pause_change: bool, paused: bool) -> bool {
        if !self.can_control() {
            let gp = self.global_paused;
            self.player_set_paused(gp);
            if !self.recently_rewound() && (!self.global_paused || self.recently_advanced()) {
                self.toggle_ready(true);
            }
            self.player_paused = self.global_paused;
            pause_change = false;
            if self.my_ready == Some(true) {
                self.notify("You are now set as not ready".into());
            } else {
                self.notify("You are now set as ready".into());
            }
            self.info("You can't pause/unpause here: only room operators control playback in managed rooms.".into());
        } else if self.is_playing_music() && self.recently_advanced() {
            self.player_set_paused(paused);
            self.player_paused = paused;
        } else if self.recently_rewound() && self.global_paused && !self.recently_advanced() {
            let gp = self.global_paused;
            self.player_set_paused(gp);
            self.player_paused = gp;
            pause_change = false;
        } else if !paused && !self.instaplay_conditions_met() {
            self.player_set_paused(true);
            self.player_paused = true;
            self.change_ready_state(true, true);
            pause_change = false;
            let waiting = self.users_not_ready();
            let mut msg = "You are now set as ready - unpause again to unpause".to_string();
            if !waiting.is_empty() {
                msg.push_str(&format!(" (waiting on: {})", waiting.join(", ")));
            }
            self.notify(msg);
        } else if secs_since(self.last_paused_on_leave_time)
            .is_some_and(|s| s < LAST_PAUSED_DIFF_THRESHOLD)
        {
            self.last_paused_on_leave_time = None;
        } else {
            let ready = !self.get_player_paused();
            self.change_ready_state(ready, false);
        }
        pause_change
    }

    fn update_global_state(
        &mut self,
        mut position: f64,
        paused: bool,
        do_seek: bool,
        set_by: Option<String>,
        message_age: f64,
    ) {
        if !paused {
            position += message_age;
        }
        if self.mpv.is_some() {
            if self.change_player_state_according_to_global_state(position, paused, do_seek, set_by)
            {
                self.tick_player_only();
            }
        } else {
            self.global_paused = paused;
            self.global_position = position;
            self.last_global_update = Some(Instant::now());
        }
    }

    fn tick_player_only(&mut self) {
        if self.mpv.is_some() && !self.mpv_loading {
            let paused = if self.file_ready() {
                self.mpv_paused
            } else {
                self.get_global_paused()
            };
            let position = self.mpv_calculated_position();
            self.update_player_status(paused, position);
        }
    }

    fn change_player_state_according_to_global_state(
        &mut self,
        position: f64,
        paused: bool,
        do_seek: bool,
        set_by: Option<String>,
    ) -> bool {
        let set_by_name = set_by.clone().unwrap_or_else(|| "Someone".into());
        let is_me = set_by.as_deref() == Some(self.username.as_str());
        let mut made = false;
        let pause_changed =
            paused != self.get_global_paused() || paused != self.get_player_paused();
        let diff = self.get_player_position() - position;
        if self.last_global_update.is_none() && self.my_file.is_some() {
            self.set_position(position);
            self.player_set_paused(paused);
            made = true;
        }
        self.global_paused = paused;
        self.global_position = position;
        self.last_global_update = Some(Instant::now());
        if do_seek {
            if !is_me {
                self.player_position_before_last_seek = self.get_player_position();
                self.set_position_ext(position, true);
                made = true;
            }
            let from = format_time(self.player_position_before_last_seek);
            self.notify(format!(
                "{set_by_name} jumped from {from} to {}",
                format_time(position)
            ));
        }
        if diff > self.cfg.rewind_threshold && !do_seek && self.cfg.rewind_on_desync && !is_me {
            self.set_position(position);
            self.notify(format!("Rewound due to time difference with {set_by_name}"));
            made = true;
        }
        if self.cfg.fastforward_on_desync
            && (!self.can_control() || self.cfg.dont_slow_down_with_me)
        {
            if diff < -FASTFORWARD_BEHIND_THRESHOLD && !do_seek {
                match self.behind_first_detected {
                    None => self.behind_first_detected = Some(Instant::now()),
                    Some(t) => {
                        let behind = secs_since(Some(t)).unwrap_or(0.0);
                        if behind > self.cfg.fastforward_threshold - FASTFORWARD_BEHIND_THRESHOLD
                            && diff < -self.cfg.fastforward_threshold
                            && !is_me
                        {
                            self.set_position(position + FASTFORWARD_EXTRA_TIME);
                            self.notify(format!(
                                "Fast-forwarded due to time difference with {set_by_name}"
                            ));
                            made = true;
                            self.behind_first_detected = Some(
                                Instant::now()
                                    + Duration::from_secs_f64(FASTFORWARD_RESET_THRESHOLD),
                            );
                        }
                    }
                }
            } else {
                self.behind_first_detected = None;
            }
        }
        if !do_seek && !paused && self.cfg.slow_on_desync {
            if self.cfg.slowdown_threshold < diff && !self.speed_changed {
                if !is_me {
                    if let Some(m) = &self.mpv {
                        m.set_speed(SLOWDOWN_RATE);
                    }
                    self.speed_changed = true;
                    self.notify(format!(
                        "Slowing down due to time difference with {set_by_name}"
                    ));
                    made = true;
                }
            } else if self.speed_changed && diff < SLOWDOWN_RESET_THRESHOLD {
                if let Some(m) = &self.mpv {
                    m.set_speed(1.0);
                }
                self.speed_changed = false;
                self.notify("Reverting speed back to normal".into());
                made = true;
            }
        }
        if !paused && pause_changed {
            self.player_set_paused(false);
            self.notify(format!("{set_by_name} unpaused"));
            made = true;
        } else if paused && pause_changed {
            if !is_me {
                let gp = self.get_global_position();
                self.set_position(gp);
            }
            self.player_set_paused(true);
            let recently_left = secs_since(self.last_left_time).is_some_and(|s| s < 3.0);
            if recently_left {
                let left = self.last_left_user.clone();
                self.notify(format!("{left} left, {set_by_name} paused"));
            } else {
                self.notify(format!(
                    "{set_by_name} paused at {}",
                    format_time(self.get_global_position())
                ));
            }
            made = true;
        }
        made
    }

    fn on_disconnect(&mut self) {
        if self.cfg.pause_on_leave {
            self.set_paused(true);
            self.last_paused_on_leave_time = Some(Instant::now());
        }
    }

    // ------------------------------------------------------- room/readiness

    fn set_username(&mut self, name: String) {
        self.username = if name.trim().is_empty() {
            format!("Anonymous{}", rand::random_range(1000..9999))
        } else {
            name.trim().to_string()
        };
    }

    fn set_room(&mut self, room: &str) {
        self.peers_media.clear();
        self.peers_with_media.clear();
        self.last_advertised = None;
        let parts: Vec<&str> = room.split(':').collect();
        let mut room = room.to_string();
        if room.starts_with('+') && parts.len() > 2 {
            room = format!("{}:{}", parts[0], parts[1]);
            self.control_passwords
                .insert(room.clone(), parts[2].to_string());
        }
        self.room = room;
    }

    fn send_room(&mut self) {
        if self.logged {
            self.had_first_playlist_index = false;
            self.send_set(json!({ "room": { "name": self.room } }));
            self.send(json!({ "List": null }));
        }
        self.re_identify_as_controller();
    }

    fn re_identify_as_controller(&mut self) {
        if is_controlled_room(&self.room)
            && let Some(pw) = self.control_passwords.get(&self.room).cloned()
        {
            self.identify_as_controller(&pw);
        }
    }

    fn identify_as_controller(&mut self, password: &str) {
        let pw: String = password
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect::<String>()
            .to_uppercase();
        self.info(format!(
            "Identifying as room operator with password '{pw}'…"
        ));
        self.last_control_password_attempt = Some(pw.clone());
        self.send_set(json!({ "controllerAuth": { "room": self.room, "password": pw } }));
    }

    fn set_user_as_controller(&mut self, name: &str) {
        if name == self.username {
            self.my_controller = true;
        } else if let Some(u) = self.users.get_mut(name) {
            u.controller = true;
        }
    }

    fn can_control(&self) -> bool {
        self.my_controller || !is_controlled_room(&self.room)
    }

    fn room_users(&self) -> impl Iterator<Item = (&String, &User)> {
        self.users.iter().filter(move |(_, u)| u.room == self.room)
    }

    fn users_not_ready(&self) -> Vec<String> {
        self.room_users()
            .filter(|(_, u)| u.is_ready_with_file() == Some(false))
            .map(|(n, _)| n.clone())
            .collect()
    }

    fn all_other_users_in_room_ready(&self) -> bool {
        self.room_users()
            .all(|(_, u)| u.is_ready_with_file() != Some(false))
    }

    fn all_users_in_room_ready(&self, require_same_filenames: bool) -> bool {
        if self.my_ready != Some(true) {
            return false;
        }
        self.room_users().all(|(_, u)| {
            if u.is_ready_with_file() == Some(false) {
                return false;
            }
            if require_same_filenames {
                match (&self.my_file, &u.file) {
                    (Some(a), Some(b)) => same_filename(&a.name, &b.name),
                    _ => false,
                }
            } else {
                true
            }
        })
    }

    fn users_in_room_count(&self) -> u32 {
        1 + self
            .room_users()
            .filter(|(_, u)| u.is_ready_with_file() == Some(true))
            .count() as u32
    }

    fn readiness_supported(&self) -> bool {
        let only_me = self
            .room_users()
            .all(|(_, u)| u.is_ready_with_file().is_none());
        !only_me && self.server_feature("readiness")
    }

    fn instaplay_conditions_met(&self) -> bool {
        if self.is_playing_music() {
            return true;
        }
        if !self.can_control() {
            return false;
        }
        match self.cfg.unpause_action.as_str() {
            _ if self.my_ready == Some(true) => true,
            "Always" => true,
            "IfOthersReady" => self.all_other_users_in_room_ready(),
            "IfMinUsersReady" => {
                self.all_other_users_in_room_ready()
                    && self.autoplay_threshold > 0
                    && self.users_in_room_count() >= self.autoplay_threshold
            }
            _ => false,
        }
    }

    fn toggle_ready(&mut self, manual: bool) {
        if !self.server_feature("readiness") {
            self.error("The server doesn't support readiness.".into());
            return;
        }
        let new = !self.my_ready.unwrap_or(false);
        self.send_set(json!({ "ready": { "isReady": new, "manuallyInitiated": manual } }));
    }

    fn change_ready_state(&mut self, new: bool, manual: bool) {
        if !self.server_feature("readiness") {
            return;
        }
        if self.my_ready != Some(new) {
            self.send_set(json!({ "ready": { "isReady": new, "manuallyInitiated": manual } }));
        }
    }

    fn autoplay_conditions_met(&self) -> bool {
        let recently_advanced = self.recently_advanced();
        self.player_paused
            && (self.autoplay || recently_advanced)
            && self.can_control()
            && self.readiness_supported()
            && self.all_users_in_room_ready(self.cfg.autoplay_require_same_filenames)
            && ((self.autoplay
                && self.autoplay_threshold > 0
                && self.users_in_room_count() >= self.autoplay_threshold)
                || recently_advanced)
    }

    fn autoplay_check(&mut self) {
        if self.autoplay_conditions_met() {
            if self.autoplay_deadline.is_none() {
                self.autoplay_deadline =
                    Some(Instant::now() + Duration::from_secs_f64(AUTOPLAY_DELAY));
            }
        } else {
            self.autoplay_deadline = None;
        }
    }

    fn autoplay_tick(&mut self) {
        let Some(deadline) = self.autoplay_deadline else {
            return;
        };
        if !self.autoplay_conditions_met() {
            self.autoplay_deadline = None;
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            self.autoplay_deadline = None;
            self.set_paused(false);
            return;
        }
        if secs_since(self.autoplay_last_osd).is_none_or(|s| s >= 1.0) {
            self.autoplay_last_osd = Some(now);
            let left = (deadline - now).as_secs_f64().ceil();
            let ready = self.users_in_room_count();
            if let Some(m) = &self.mpv {
                m.osd(
                    &format!("All users ready ({ready}) - autoplaying in {left}"),
                    1000,
                );
            }
        }
    }

    // --------------------------------------------------------------- files

    fn send_file(&mut self) {
        if !self.logged {
            return;
        }
        if let Some(f) = &self.my_file {
            let mut file = json!({ "name": f.name, "duration": f.duration, "size": f.size });
            // Only in raw filename mode: the options reveal the URLs.
            let raw_names = self.cfg.filename_privacy_mode == "SendRaw";
            if raw_names
                && let Some(entries) = &self.last_advertised
                && let Some(payload) = media_opts::encode(&self.room, entries)
            {
                file[media_opts::FEATURE_KEY] = json!(payload);
            }
            self.send_set(json!({ "file": file }));
            self.send(json!({ "List": null }));
        }
    }

    fn update_file(&mut self, filename: String, duration: f64, path: String) {
        self.last_updated_file_time = Some(Instant::now());
        let mut filename = filename;
        let mut size: u64 = 0;
        if is_url(&path) {
            filename = path.clone();
        } else if let Ok(meta) = std::fs::metadata(&path) {
            size = meta.len();
            self.known_paths
                .insert(filename.clone(), PathBuf::from(&path));
        }
        let name = match self.cfg.filename_privacy_mode.as_str() {
            "SendHashed" => hash_filename(&filename, false),
            "DoNotSend" => HIDDEN_FILENAME.to_string(),
            _ => filename.clone(),
        };
        let size = match self.cfg.filesize_privacy_mode.as_str() {
            "SendHashed" => json!(hash_filesize(size)),
            "DoNotSend" => json!(0),
            _ => json!(size),
        };
        self.my_file = Some(FileInfo {
            name: name.clone(),
            duration,
            size,
        });
        self.my_file_path = Some(path);
        self.send_file();
        let names: Vec<String> = self.users.keys().cloned().collect();
        for n in names {
            self.check_file_mismatch(&n);
        }
        self.change_to_playlist_index_from_filename(&name);
    }

    /// Ask mpv to load something. All loads go through here.
    fn open_file(&mut self, path: &str, reset_position: bool) {
        let Some(mpv) = self.mpv.clone() else {
            self.error(format!(
                "Can't open '{path}': mpv isn't running. Use 'Restart mpv' first."
            ));
            return;
        };
        self.last_playlist_index_change = Instant::now();
        self.mpv_loading = true;
        self.file_loaded_at = None;
        let entry = if is_url(path) {
            path.to_string()
        } else {
            basename(path)
        };
        let opts = self.media_opts.get(&entry).cloned().unwrap_or_default();
        mpv.load_file(path, &opts);
        self.loaded_entry = Some(entry);
        self.loaded_opts = opts;
        self.applied_subs.clear();
        if reset_position {
            let mut t = Instant::now();
            if is_url(path) {
                t += Duration::from_secs_f64(STREAM_ADDITIONAL_IGNORE_TIME);
            }
            self.last_reset_time = Some(t);
            self.mpv_position = 0.0;
            self.last_rewind_time = Some(Instant::now());
            self.rewind_check_until = Some(Instant::now() + Duration::from_millis(1600));
            self.autoplay_check();
        }
        self.info(format!(
            "Loading {}…",
            if is_url(path) {
                path.to_string()
            } else {
                basename(path)
            }
        ));
    }

    fn handle_mpv(&mut self, ev: MpvEvent) {
        match ev {
            MpvEvent::Paused(p) => {
                self.mpv_paused = p;
                self.mpv_position_at = Instant::now();
            }
            MpvEvent::Position(p) => {
                self.mpv_position = if self.recently_reset() {
                    0.0
                } else {
                    p.max(0.0)
                };
                self.mpv_position_at = Instant::now();
            }
            MpvEvent::Duration(d) => {
                if let Some(f) = &mut self.my_file
                    && (f.duration - d).abs() > 1.0
                    && self.file_loaded_at.is_some()
                {
                    f.duration = d;
                    self.send_file();
                }
            }
            MpvEvent::Eof(true) => {
                if self.not_just_changed_playlist()
                    && let Some(f) = &mut self.my_file
                {
                    f.duration = self.mpv_position;
                }
            }
            MpvEvent::Eof(false) => {}
            MpvEvent::FileLoaded {
                path,
                filename,
                duration,
            } => {
                self.mpv_loading = false;
                self.file_loaded_at = Some(Instant::now());
                self.failed_entry = None;
                self.update_file(filename, duration, path);
                if let Some(entry) = self.loaded_entry.clone()
                    && let Some(opts) = self.media_opts.get(&entry).cloned()
                {
                    self.add_missing_subs(&entry, &opts);
                }
                if !self.recently_reset() {
                    let gp = self.get_global_position();
                    self.player_seek(gp);
                }
                let gp = self.get_global_paused();
                self.mpv_paused = !gp;
                self.player_set_paused(gp);
            }
            MpvEvent::ChatInput(text) => self.send_chat(text),
            MpvEvent::SubAddFailed { url, error } => {
                self.error(format!(
                    "Couldn't load subtitles from {url}: mpv says '{error}'."
                ));
            }
            MpvEvent::LoadFailed { path, reason } => {
                self.mpv_loading = false;
                self.failed_entry = self.loaded_entry.clone();
                let shown = if is_url(&path) {
                    path.clone()
                } else {
                    basename(&path)
                };
                // Shared options (e.g. a referrer) may have arrived while this
                // load was in flight: retry once with them instead of failing.
                if let Some(entry) = self.loaded_entry.clone()
                    && let Some(opts) = self.media_opts.get(&entry).cloned()
                    && opts != self.loaded_opts
                    && opts.referrer.is_some()
                {
                    let from = self
                        .media_from
                        .get(&entry)
                        .cloned()
                        .unwrap_or_else(|| "you".into());
                    self.info(format!(
                        "'{shown}' failed without the referrer shared by {from}; retrying with it."
                    ));
                    self.failed_entry = None;
                    self.open_file(&path, true);
                    return;
                }
                self.error(format!("Couldn't play '{shown}': {reason}"));
            }
            MpvEvent::Started(m) => {
                self.player_starting = false;
                if self.shutting_down {
                    m.quit();
                    return;
                }
                self.mpv = Some(m);
                self.mpv_paused = true;
                self.mpv_loading = false;
                self.info("mpv is ready.".into());
                if std::mem::take(&mut self.reload_after_start)
                    && let Some(i) = self.playlist_index
                {
                    self.switch_to_new_playlist_index(i, false, None);
                }
            }
            MpvEvent::StartFailed(e) => {
                self.player_starting = false;
                self.reload_after_start = false;
                self.error(format!("Couldn't start mpv: {e}"));
            }
            MpvEvent::Exited {
                message,
                closed_by_user,
            } => {
                self.mpv = None;
                self.mpv_loading = false;
                self.file_loaded_at = None;
                if self.shutting_down {
                    return;
                }
                if closed_by_user {
                    // Like the official client: closing the player ends the
                    // session (tools like ani-cli start a new one per episode).
                    self.info("mpv was closed, so syncplay-rs is closing too.".into());
                    self.ctx
                        .send_viewport_cmd(eframe::egui::ViewportCommand::Close);
                } else {
                    self.error(format!("{message}. Press 'Restart mpv' to open it again."));
                }
            }
        }
    }

    /// Starts mpv in the background; the result arrives as
    /// `MpvEvent::Started`/`StartFailed`, so the client keeps running
    /// (connecting, chatting, handling Shutdown) while mpv comes up.
    fn start_player(&mut self) {
        self.mpv_gen += 1;
        let generation = self.mpv_gen;
        self.mpv = None;
        self.player_starting = true;
        // A configured absolute path can go stale (a Nix store path after a
        // rebuild, an uninstalled copy); look the same name up on PATH then.
        if let Some(name) = mpv::path_fallback(&self.cfg.player_path) {
            self.info(format!(
                "Player path '{}' no longer exists; using '{name}' from PATH instead.",
                self.cfg.player_path
            ));
            self.cfg.player_path = name;
        }
        self.info(format!("Starting mpv ({})…", self.cfg.player_path));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let main = self.mpv_events.clone();
        tokio::spawn(async move {
            while let Some(e) = rx.recv().await {
                if main.send((generation, e)).is_err() {
                    break;
                }
            }
        });
        let (path, args) = (self.cfg.player_path.clone(), self.cfg.player_args.clone());
        let chat = self.chat_options();
        tokio::spawn(async move {
            let ev = match mpv::spawn(&path, &args, chat, tx.clone()).await {
                Ok(m) => MpvEvent::Started(m),
                Err(e) => MpvEvent::StartFailed(format!("{e:#}")),
            };
            let _ = tx.send(ev);
        });
    }

    fn restart_player(&mut self) {
        if let Some(m) = self.mpv.take() {
            m.quit();
        }
        self.reload_after_start = true;
        self.start_player();
    }

    // ------------------------------------------------------------ playlist

    fn shared_playlist_enabled(&self) -> bool {
        if self
            .server_features
            .get("sharedPlaylists")
            .and_then(Value::as_bool)
            == Some(false)
        {
            false
        } else {
            self.cfg.shared_playlist_enabled
        }
    }

    fn trust(&self, url: &str) -> UrlTrust {
        trust::check(
            url,
            &self.cfg.trusted_domains,
            self.cfg.only_switch_to_trusted_domains,
        )
    }

    /// Finds a local playlist entry on disk, or explains why it can't.
    fn resolve_local(&self, filename: &str) -> Result<PathBuf, String> {
        if let Some(p) = self.known_paths.get(filename).filter(|p| p.is_file()) {
            return Ok(p.clone());
        }
        if let Some(p) = self.media.find(filename) {
            return Ok(p);
        }
        let dirs = self.media.dirs();
        if dirs.is_empty() {
            Err("not found: you have no media directories set, so files added by others can't be located. \
                 Add your video folders under 'Media directories…' in the top bar."
                .into())
        } else if !self.media.has_scanned() {
            Err("still scanning your media directories, try again in a moment".into())
        } else {
            Err(format!(
                "no file with exactly this name exists in your media directories ({})",
                dirs.join(", ")
            ))
        }
    }

    fn not_just_changed_playlist(&self) -> bool {
        self.last_playlist_index_change.elapsed().as_secs_f64()
            > PLAYLIST_LOAD_NEXT_FILE_TIME_FROM_END_THRESHOLD
    }

    fn change_to_playlist_index_from_filename(&mut self, filename: &str) {
        let Some(index) = self.playlist.iter().position(|f| f == filename) else {
            return;
        };
        if Some(index) != self.playlist_index {
            self.change_to_playlist_index(index, None, true);
        } else if self.queued_index_filename.as_deref() != Some(filename) {
            self.rewind_file();
        }
    }

    /// `by`: `None` when the change originates here, `Some(user)` when the
    /// server reports it.
    fn change_to_playlist_index(&mut self, index: usize, by: Option<String>, reset_position: bool) {
        if self.playlist.is_empty() {
            return;
        }
        if by.is_none() && !self.shared_playlist_enabled() {
            return;
        }
        self.last_playlist_index_change = Instant::now();
        let Some(filename) = self.playlist.get(index).cloned() else {
            return;
        };
        if by.is_some() && self.my_file.as_ref().is_some_and(|f| f.name == filename) {
            self.playlist_index = Some(index);
            return;
        }
        self.playlist_index = Some(index);
        match by {
            None => {
                if self.logged && self.shared_playlist_enabled() {
                    self.send_set(json!({ "playlistIndex": { "index": index } }));
                    if reset_position {
                        self.send(
                            json!({ "State": { "playstate": { "position": 0, "paused": true } } }),
                        );
                        self.last_advance_time = Some(Instant::now());
                        self.autoplay_check();
                    }
                }
            }
            Some(user) => {
                let who = if user.is_empty() {
                    "Someone".to_string()
                } else {
                    user
                };
                self.notify(format!("{who} changed the playlist selection"));
                self.switch_to_new_playlist_index(index, reset_position, Some(who));
            }
        }
    }

    /// Automatic switch (someone else selected it, or the playlist advanced).
    fn switch_to_new_playlist_index(
        &mut self,
        index: usize,
        reset_position: bool,
        by: Option<String>,
    ) {
        if !self.shared_playlist_enabled() {
            self.warn("Not switching files: shared playlists are disabled.".into());
            return;
        }
        let Some(filename) = self.playlist.get(index).cloned() else {
            return;
        };
        self.queued_index_filename = Some(filename.clone());
        self.last_playlist_index_change = Instant::now();
        if self.mpv.is_none() && self.player_starting {
            // Happens when joining a room before mpv is up: open it once ready.
            self.reload_after_start = true;
            self.info(format!("Will open '{filename}' as soon as mpv is ready."));
            return;
        }
        if self.mpv.is_none() {
            self.error(format!(
                "Can't switch to '{filename}': mpv isn't running. Use 'Restart mpv'."
            ));
            return;
        }
        if is_url(&filename) {
            // Another syncplay-rs user picked it: wait (max 4s) for their file
            // update, which carries the entry's subtitles/referrer.
            let defer = by
                .as_ref()
                .is_some_and(|u| self.peers_with_media.contains(u))
                && !self.media_opts.contains_key(&filename)
                && self.no_defer_entry.as_deref() != Some(filename.as_str());
            if defer {
                self.pending_switch = Some((
                    index,
                    reset_position,
                    by,
                    Instant::now() + Duration::from_secs(4),
                ));
                return;
            }
            self.no_defer_entry = None;
            let trust = self.trust(&filename);
            if trust.is_trusted() {
                self.open_file(&filename, reset_position);
            } else {
                self.ask_about_url(&filename, &trust, by, reset_position);
            }
            return;
        }
        match self.resolve_local(&filename) {
            Ok(path) => self.open_file(&path.to_string_lossy(), reset_position),
            Err(why) => {
                let who = by
                    .map(|b| format!(" (selected by {b})"))
                    .unwrap_or_default();
                self.error(format!("Can't switch to '{filename}'{who}: {why}"));
            }
        }
    }

    fn ask_about_url(
        &mut self,
        url: &str,
        trust: &UrlTrust,
        by: Option<String>,
        reset_position: bool,
    ) {
        if self.prompts.values().any(|p| p.url == url) {
            return;
        }
        let domain = trust.addable_domain().unwrap_or("").to_string();
        let reason = trust.explain();
        let who = by.clone().unwrap_or_else(|| "You".into());
        self.warn(format!(
            "{who} selected {url}, but it wasn't opened automatically because {reason}."
        ));
        let id = self.next_prompt_id;
        self.next_prompt_id += 1;
        self.prompts.insert(
            id,
            PendingPrompt {
                url: url.to_string(),
                domain: domain.clone(),
                reset_position,
            },
        );
        self.view.lock().unwrap().prompts.push_back(Prompt {
            id,
            url: url.to_string(),
            domain,
            reason,
            by,
        });
    }

    /// Manual double-click on a playlist entry. Explains every refusal.
    fn activate_playlist(&mut self, index: usize) {
        let Some(filename) = self.playlist.get(index).cloned() else {
            return;
        };
        if self.my_file.as_ref().is_some_and(|f| f.name == filename) {
            self.info(format!(
                "'{filename}' is already playing; nothing to switch to."
            ));
            if self.playlist_index != Some(index) {
                self.change_to_playlist_index(index, None, false);
            }
            return;
        }
        if self.mpv.is_none() {
            self.error("Can't play anything: mpv isn't running. Press 'Restart mpv'.".into());
            return;
        }
        self.explain_sharing_limits();
        if is_url(&filename) {
            let trust = self.trust(&filename);
            match &trust {
                UrlTrust::Trusted => self.open_file(&filename, true),
                UrlTrust::Malformed { .. } => {
                    self.error(format!("Can't play '{filename}': {}", trust.explain()))
                }
                _ => self.ask_about_url(&filename, &trust, None, true),
            }
            return;
        }
        match self.resolve_local(&filename) {
            Ok(path) => self.open_file(&path.to_string_lossy(), true),
            Err(why) => self.error(format!("Can't play '{filename}': {why}")),
        }
    }

    fn explain_sharing_limits(&mut self) {
        if !self.logged {
            self.warn(
                "You're not connected, so this selection won't be shared with the room.".into(),
            );
        } else if !self.shared_playlist_enabled() {
            let why = if self.cfg.shared_playlist_enabled {
                "the server has them disabled"
            } else {
                "you have them disabled in your config"
            };
            self.warn(format!(
                "Shared playlists are off ({why}), so others won't follow this selection."
            ));
        }
    }

    fn activate_user_file(&mut self, user: &str) {
        let Some(u) = self.users.get(user) else {
            return;
        };
        if u.room != self.room {
            let room = u.room.clone();
            self.join_room(room);
            return;
        }
        let Some(f) = u.file.clone() else {
            self.info(format!("{user} isn't playing anything."));
            return;
        };
        if self.my_file.as_ref().is_some_and(|m| m.name == f.name) {
            self.info(format!("You're already playing '{}'.", f.name));
            return;
        }
        if f.name == HIDDEN_FILENAME {
            self.error(format!(
                "Can't open {user}'s file: they hide their filename (privacy mode)."
            ));
            return;
        }
        if is_url(&f.name) {
            let trust = self.trust(&f.name);
            if trust.is_trusted() {
                self.open_file(&f.name, false);
            } else if let UrlTrust::Malformed { .. } = trust {
                self.error(format!("Can't open '{}': {}", f.name, trust.explain()));
            } else {
                self.ask_about_url(&f.name, &trust, None, false);
            }
            return;
        }
        match self.resolve_local(&f.name) {
            Ok(p) => self.open_file(&p.to_string_lossy(), false),
            Err(why) => self.error(format!("Can't open {user}'s file '{}': {why}", f.name)),
        }
    }

    fn valid_index_for_new_playlist(&self, new: &[String]) -> usize {
        let Some(idx) = self.playlist_index else {
            return 0;
        };
        if new.len() <= 1 {
            return 0;
        }
        for i in idx..self.playlist.len() {
            if let Some(pos) = new.iter().position(|f| f == &self.playlist[i]) {
                return pos;
            }
        }
        for i in (1..=idx.min(self.playlist.len().saturating_sub(1))).rev() {
            if let Some(pos) = new.iter().position(|f| f == &self.playlist[i]) {
                return if pos < new.len() - 1 { pos + 1 } else { pos };
            }
        }
        0
    }

    fn change_playlist(
        &mut self,
        files: Vec<String>,
        by: Option<String>,
        reset_index: bool,
        from_server: bool,
    ) {
        if from_server && self.playlist_may_need_restoring {
            self.playlist_may_need_restoring = false;
            if self.shared_playlist_enabled()
                && files.is_empty()
                && by.is_none()
                && !self.playlist.is_empty()
                && self.playlist_room == self.room
            {
                self.info("Restoring the playlist after reconnecting…".into());
                self.send_set(json!({ "playlistChange": { "files": self.playlist } }));
                if let Some(i) = self.playlist_index {
                    self.send_set(json!({ "playlistIndex": { "index": i } }));
                }
                return;
            }
        }
        self.queued_index_filename = None;
        self.playlist_may_need_restoring = false;
        if self.playlist == files {
            if reset_index && self.playlist_index != Some(0) {
                self.change_to_playlist_index(0, None, false);
            }
            return;
        }
        self.media_opts
            .retain(|k, _| files.contains(k) || self.loaded_entry.as_deref() == Some(k.as_str()));
        self.media_from.retain(|k, _| files.contains(k));
        let new_index = if reset_index {
            0
        } else {
            self.valid_index_for_new_playlist(&files)
        };
        self.playlist = files;
        self.playlist_room = self.room.clone();
        match (from_server, by) {
            (false, _) => {
                if self.logged && self.shared_playlist_enabled() {
                    self.send_set(json!({ "playlistChange": { "files": self.playlist } }));
                    self.change_to_playlist_index(new_index, None, false);
                } else {
                    self.playlist_index = if self.playlist.is_empty() {
                        None
                    } else {
                        Some(new_index.min(self.playlist.len() - 1))
                    };
                }
            }
            (true, Some(user)) => self.info(format!("{user} updated the playlist")),
            (true, None) => {}
        }
        let unplayable: Vec<String> = self
            .playlist
            .iter()
            .filter_map(|f| match self.item_state(f) {
                ItemState::Ok => None,
                ItemState::Untrusted(d) => Some(format!("• {f}: domain '{d}' isn't trusted")),
                ItemState::Blocked(why) => Some(format!("• {f}: {why}")),
            })
            .collect();
        if from_server && !unplayable.is_empty() {
            self.warn(format!(
                "Some playlist entries can't be switched to automatically:\n{}",
                unplayable.join("\n")
            ));
        }
        self.advertise_media();
    }

    fn add_to_playlist(&mut self, items: Vec<String>) {
        let was_empty = self.playlist.is_empty();
        let mut new = self.playlist.clone();
        for item in items {
            let item = item.trim().to_string();
            if item.is_empty() {
                continue;
            }
            let name = if is_url(&item) {
                if let UrlTrust::Malformed { reason } = self.trust(&item) {
                    self.error(format!(
                        "Not adding '{item}': it isn't a valid URL ({reason})."
                    ));
                    continue;
                }
                item.clone()
            } else {
                let path = PathBuf::from(&item);
                if path.is_dir() {
                    self.error(format!(
                        "'{item}' is a folder; only files can be added to the playlist."
                    ));
                    continue;
                }
                if !path.is_file() {
                    self.error(format!("Not adding '{item}': file doesn't exist."));
                    continue;
                }
                let name = basename(&item);
                let in_media_dir = self.media.dirs().iter().any(|d| path.starts_with(d));
                if !in_media_dir {
                    self.info(format!(
                        "Note: '{name}' isn't inside your media directories. It works for you this session, \
                         but others need a file with the same name in their media directories."
                    ));
                }
                self.known_paths.insert(name.clone(), path);
                name
            };
            if new.contains(&name) {
                self.error(format!(
                    "'{name}' is already in the playlist; Syncplay doesn't allow duplicate entries."
                ));
                continue;
            }
            new.push(name);
        }
        if new.len() == self.playlist.len() {
            return;
        }
        if !self.logged {
            self.warn(
                "Not connected: the playlist change is local only until you reconnect.".into(),
            );
        }
        self.change_playlist(new, None, false, false);
        if was_empty && self.my_file.is_none() && !self.playlist.is_empty() {
            self.activate_playlist(0);
        }
    }

    fn advance_playlist_check(&mut self) {
        if !self.shared_playlist_enabled() {
            return;
        }
        let position = self.player_position;
        let len = self.my_file.as_ref().map(|f| f.duration).unwrap_or(0.0);
        if len > PLAYLIST_LOAD_NEXT_FILE_MINIMUM_LENGTH
            && (position - len).abs() < PLAYLIST_LOAD_NEXT_FILE_TIME_FROM_END_THRESHOLD
            && self.not_just_changed_playlist()
        {
            self.load_next_file();
        }
    }

    fn not_playing_current_index(&self) -> bool {
        match self.playlist_index.and_then(|i| self.playlist.get(i)) {
            Some(name) => self.my_file.as_ref().is_none_or(|f| &f.name != name),
            None => true,
        }
    }

    fn there_is_next(&self) -> bool {
        let Some(i) = self.playlist_index else {
            return false;
        };
        if self.playlist.len() == 1 && !self.cfg.loop_single_files {
            false
        } else if self.playlist.len() <= i + 1 {
            self.cfg.loop_at_end_of_playlist || self.is_playing_music()
        } else {
            true
        }
    }

    fn load_next_file(&mut self) {
        if self.not_playing_current_index() {
            return;
        }
        if self.playlist.len() == 1 && (self.cfg.loop_single_files || self.is_playing_music()) {
            self.last_playlist_index_change = Instant::now();
            self.rewind_file();
            self.set_paused(false);
        } else if self.there_is_next() {
            let i = self.playlist_index.unwrap_or(0);
            let next = if self.playlist.len() <= i + 1 {
                0
            } else {
                i + 1
            };
            let name = self.playlist[next].clone();
            let can = if is_url(&name) {
                self.trust(&name).is_trusted()
            } else {
                self.resolve_local(&name).is_ok()
            };
            if can {
                self.last_advance_time = Some(Instant::now());
            }
            self.switch_to_new_playlist_index(next, true, Some("Playlist auto-advance".into()));
        }
    }

    // ------------------------------------------------------------ commands

    fn join_room(&mut self, room: String) {
        let room = room.trim().to_string();
        if room.is_empty() {
            self.error("Room name can't be empty.".into());
            return;
        }
        self.set_room(&room);
        self.autoplay = false;
        self.autoplay_deadline = None;
        if !self.logged {
            self.warn(format!(
                "Not connected; you'll join '{}' once connected.",
                self.room
            ));
            return;
        }
        self.send_room();
        self.info(format!("Joined room '{}'", self.room));
    }

    fn chat_options(&self) -> mpv::ChatOptions {
        mpv::ChatOptions {
            input: self.cfg.chat_input_enabled,
            output: self.cfg.chat_output_enabled,
            mode: self.cfg.chat_output_mode,
        }
    }

    /// Applies what changed in the Settings tab and saves it to
    /// syncplay.ini, under the keys the official client uses.
    fn apply_settings(&mut self, s: Settings) {
        let py = |b: bool| if b { "True" } else { "False" };
        let mut saves = Vec::new();
        if s.chat_input != self.cfg.chat_input_enabled {
            self.cfg.chat_input_enabled = s.chat_input;
            saves.push(("gui", "chatinputenabled", py(s.chat_input)));
        }
        if s.chat_output != self.cfg.chat_output_enabled {
            self.cfg.chat_output_enabled = s.chat_output;
            saves.push(("gui", "chatoutputenabled", py(s.chat_output)));
        }
        if s.chat_mode != self.cfg.chat_output_mode {
            self.cfg.chat_output_mode = s.chat_mode;
            saves.push(("gui", "chatoutputmode", s.chat_mode.as_str()));
        }
        // The chat script applies these without restarting mpv.
        if !saves.is_empty()
            && let Some(mpv) = &self.mpv
        {
            mpv.set_chat(self.chat_options());
        }
        if s.check_for_updates != self.cfg.check_for_updates_automatically {
            self.cfg.check_for_updates_automatically = s.check_for_updates;
            saves.push((
                "general",
                "checkforupdatesautomatically",
                py(s.check_for_updates),
            ));
        }
        for (section, key, value) in saves {
            if let Err(e) = self.cfg.save_option(section, key, value) {
                self.error(format!(
                    "Setting changed for this session, but saving it failed: {e:#}"
                ));
                break;
            }
        }
    }

    fn add_trusted_domain(&mut self, domain: &str) {
        if !self
            .cfg
            .trusted_domains
            .iter()
            .any(|d| d.eq_ignore_ascii_case(domain))
        {
            self.cfg.trusted_domains.push(domain.to_string());
            match self.cfg.save_trusted_domains() {
                Ok(()) => self.info(format!(
                    "Added '{domain}' to trusted domains (saved to {}).",
                    self.cfg.path.display()
                )),
                Err(e) => self.error(format!(
                    "Added '{domain}' to trusted domains for this session, but saving failed: {e:#}"
                )),
            }
        }
        // Prompts for URLs that are now trusted are resolved.
        let now_trusted: Vec<u64> = self
            .prompts
            .iter()
            .filter(|(_, p)| self.trust(&p.url).is_trusted())
            .map(|(id, _)| *id)
            .collect();
        for id in now_trusted {
            self.prompts.remove(&id);
        }
    }

    // ------------------------------------------------------------- updates

    /// Asks GitHub for a newer release in the background. An automatic
    /// check (`manual` false) stays quiet unless it finds one.
    fn check_for_updates(&mut self, manual: bool) {
        if matches!(
            self.update,
            UpdateState::Checking | UpdateState::Installing(_) | UpdateState::Installed(_)
        ) {
            return;
        }
        if manual {
            self.update = UpdateState::Checking;
        }
        let tx = self.update_events.clone();
        tokio::task::spawn_blocking(move || {
            let result = update::check().map_err(|e| format!("{e:#}"));
            let _ = tx.send(UpdateEvent::Checked { result, manual });
        });
    }

    fn install_update(&mut self) {
        let UpdateState::Available {
            version,
            blocked: None,
        } = &self.update
        else {
            return;
        };
        let version = version.clone();
        self.info(format!("Downloading syncplay-rs {version}…"));
        self.update = UpdateState::Installing(version.clone());
        let tx = self.update_events.clone();
        tokio::task::spawn_blocking(move || {
            let result = update::install(&version).map_err(|e| format!("{e:#}"));
            let _ = tx.send(UpdateEvent::Installed(result));
        });
    }

    fn handle_update(&mut self, ev: UpdateEvent) {
        match ev {
            UpdateEvent::Checked {
                result: Ok(Some(version)),
                ..
            } => {
                let blocked = update::cannot_self_update();
                match &blocked {
                    None => self.info(format!(
                        "syncplay-rs {version} is out (you have {}). Press 'Update to {version}' to install it.",
                        update::CURRENT
                    )),
                    Some(why) => self.info(format!(
                        "syncplay-rs {version} is out (you have {}), but {why}.",
                        update::CURRENT
                    )),
                }
                self.update = UpdateState::Available { version, blocked };
            }
            UpdateEvent::Checked {
                result: Ok(None),
                manual,
            } => {
                if manual {
                    self.info(format!(
                        "syncplay-rs {} is the latest version.",
                        update::CURRENT
                    ));
                }
                self.update = UpdateState::UpToDate;
            }
            UpdateEvent::Checked {
                result: Err(e),
                manual,
            } => {
                if manual {
                    self.error(format!("Couldn't check for updates: {e}"));
                    self.update = UpdateState::Failed(e);
                } else {
                    self.update = UpdateState::Idle;
                }
            }
            UpdateEvent::Installed(Ok(version)) => {
                self.info(format!(
                    "Updated to syncplay-rs {version}. It starts the next time you open syncplay-rs."
                ));
                self.update = UpdateState::Installed(version);
            }
            UpdateEvent::Installed(Err(e)) => {
                self.error(format!("Couldn't install the update: {e}"));
                self.update = UpdateState::Failed(e);
            }
        }
    }

    /// Sends chat typed in the window or in mpv's chat prompt.
    fn send_chat(&mut self, msg: String) {
        let msg = msg.replace(['\n', '\r'], " ");
        if msg.trim().is_empty() {
            return;
        }
        if !self.logged {
            self.error("Message not sent: you're not connected.".into());
            return;
        }
        if !self.server_feature("chat") {
            self.error("Message not sent: this server doesn't support chat.".into());
            return;
        }
        let max = self
            .server_features
            .get("maxChatMessageLength")
            .and_then(Value::as_u64)
            .unwrap_or(150) as usize;
        let chars: Vec<char> = msg.chars().collect();
        if chars.len() > max {
            self.info(format!(
                "Message longer than the server's {max}-character limit; sending it in parts."
            ));
        }
        for chunk in chars.chunks(max.max(1)) {
            self.send(json!({ "Chat": chunk.iter().collect::<String>() }));
        }
    }

    fn handle_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Connect {
                host,
                port,
                name,
                room,
                password,
            } => {
                let changed_pw = password != self.cfg.password;
                self.cfg.host = host.trim().to_string();
                self.cfg.port = port;
                self.cfg.name = name.trim().to_string();
                self.cfg.room = room.trim().to_string();
                self.cfg.password = password;
                if let Err(e) = self.cfg.save_connection() {
                    self.warn(format!("Couldn't save connection settings: {e:#}"));
                }
                if changed_pw {
                    let _ =
                        self.cfg
                            .save_option("server_data", "password", &self.cfg.password.clone());
                }
                let name = self.cfg.name.clone();
                self.set_username(name);
                let room = if self.cfg.room.is_empty() {
                    self.username.clone()
                } else {
                    self.cfg.room.clone()
                };
                self.set_room(&room);
                self.connect();
            }
            Cmd::Reconnect => match &self.net {
                Some(n) => {
                    let _ = n.send(NetCmd::Reconnect);
                }
                None => self.connect(),
            },
            Cmd::JoinRoom(r) => self.join_room(r),
            Cmd::Chat(msg) => self.send_chat(msg),
            Cmd::CheckForUpdates => self.check_for_updates(true),
            Cmd::InstallUpdate => self.install_update(),
            Cmd::SetReady(r) => {
                if !self.logged {
                    self.error("Can't change readiness: not connected.".into());
                } else if !self.server_feature("readiness") {
                    self.error("This server doesn't support readiness.".into());
                } else {
                    self.change_ready_state(r, true);
                }
            }
            Cmd::SetAutoplay(on, threshold) => {
                self.autoplay = on;
                self.autoplay_threshold = threshold;
                if on && !self.can_control() {
                    self.warn("Autoplay won't trigger: only room operators can control playback in this managed room.".into());
                }
                self.autoplay_check();
            }
            Cmd::ActivatePlaylist(i) => self.activate_playlist(i),
            Cmd::ActivateUserFile(u) => self.activate_user_file(&u),
            Cmd::AddToPlaylist(items) => self.add_to_playlist(items),
            Cmd::RemoveFromPlaylist(i) => {
                if i < self.playlist.len() {
                    let mut new = self.playlist.clone();
                    new.remove(i);
                    self.change_playlist(new, None, false, false);
                }
            }
            Cmd::MovePlaylistItem { from, to } => {
                if from < self.playlist.len() && to < self.playlist.len() && from != to {
                    let mut new = self.playlist.clone();
                    let item = new.remove(from);
                    new.insert(to, item);
                    self.change_playlist(new, None, false, false);
                }
            }
            Cmd::TrustDomain(d) => {
                self.add_trusted_domain(&d);
                if self.not_playing_current_index()
                    && let Some(i) = self.playlist_index
                {
                    let name = self.playlist.get(i).cloned().unwrap_or_default();
                    if is_url(&name) && self.trust(&name).is_trusted() {
                        self.switch_to_new_playlist_index(i, false, None);
                    }
                }
            }
            Cmd::SetTrustedDomains(list, only_trusted) => {
                let list: Vec<String> = list
                    .into_iter()
                    .map(|d| d.trim().to_string())
                    .filter(|d| !d.is_empty())
                    .collect();
                let unique: Vec<String> = {
                    let mut seen = HashSet::new();
                    list.into_iter()
                        .filter(|d| seen.insert(d.to_lowercase()))
                        .collect()
                };
                self.cfg.trusted_domains = unique;
                self.cfg.only_switch_to_trusted_domains = only_trusted;
                let r1 = self.cfg.save_trusted_domains();
                let r2 = self.cfg.save_option(
                    "client_settings",
                    "onlyswitchtotrusteddomains",
                    if only_trusted { "True" } else { "False" },
                );
                match r1.and(r2) {
                    Ok(()) => self.info("Trusted domains updated.".into()),
                    Err(e) => self.error(format!(
                        "Trusted domains updated for this session, but saving failed: {e:#}"
                    )),
                }
            }
            Cmd::SetSettings(s) => self.apply_settings(s),
            Cmd::SetMediaDirectories(list) => {
                let mut seen = HashSet::new();
                let mut dirs = Vec::new();
                for d in list {
                    let d = d.trim().to_string();
                    if d.is_empty() || !seen.insert(d.clone()) {
                        continue;
                    }
                    if !Path::new(&d).is_dir() {
                        self.error(format!(
                            "Media directory '{d}' doesn't exist or isn't a folder; keeping it anyway."
                        ));
                    }
                    dirs.push(d);
                }
                self.cfg.media_search_directories = dirs.clone();
                self.media.set_dirs(dirs);
                match self.cfg.save_media_search_directories() {
                    Ok(()) => self.info(format!(
                        "Media directories updated (saved to {}); scanning…",
                        self.cfg.path.display()
                    )),
                    Err(e) => self.error(format!(
                        "Media directories updated for this session, but saving failed: {e:#}"
                    )),
                }
            }
            Cmd::PromptTrustAndPlay(id) => {
                if let Some(p) = self.prompts.remove(&id) {
                    if !p.domain.is_empty() {
                        self.add_trusted_domain(&p.domain);
                    }
                    self.open_file(&p.url, p.reset_position);
                }
            }
            Cmd::PromptPlayOnce(id) => {
                if let Some(p) = self.prompts.remove(&id) {
                    self.open_file(&p.url, p.reset_position);
                }
            }
            Cmd::PromptDismiss(id) => {
                if let Some(p) = self.prompts.remove(&id) {
                    self.info(format!("Not opening {}.", p.url));
                }
            }
            Cmd::RestartPlayer => self.restart_player(),
            Cmd::Shutdown => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controlled_rooms() {
        assert!(is_controlled_room("+movie:ABCDEF123456"));
        assert!(!is_controlled_room("movie"));
        assert!(!is_controlled_room("+movie:short"));
    }

    #[test]
    fn versions() {
        assert!(meets_min_version("1.7.6", "1.4.0"));
        assert!(!meets_min_version("1.3.9", "1.4.0"));
        assert!(meets_min_version("1.10.0", "1.9.0"));
    }

    #[test]
    fn filenames() {
        assert_eq!(
            strip_filename("My.Movie_(2020).mkv", false),
            "MyMovie2020mkv"
        );
        assert!(same_filename("My.Movie.mkv", "my movie mkv"));
        assert!(same_filename(
            "https://x.com/a/My%20Movie.mkv",
            "My Movie.mkv"
        ));
        assert_eq!(hash_filename("abc", false).len(), 12);
        assert_eq!(format_time(3725.0), "1:02:05");
        assert_eq!(format_time(65.0), "01:05");
    }

    #[test]
    fn truncated_server_names_match() {
        let long = format!("https://cdn.example/p?t={}", "x".repeat(600));
        let truncated: String = long.chars().take(SERVER_FILENAME_LIMIT).collect();
        assert!(same_filename(&long, &truncated));
        assert!(same_filename(&truncated, &long));
        let other: String = format!("https://cdn.example/p?t={}", "y".repeat(600))
            .chars()
            .take(SERVER_FILENAME_LIMIT)
            .collect();
        assert!(!same_filename(&long, &other));
    }

    #[test]
    fn percent() {
        assert_eq!(percent_decode("a%20b%zz%4"), "a b%zz%4");
    }

    /// End-to-end test against a real Syncplay server. Run with:
    /// `SYNCPLAY_TEST_SERVER=127.0.0.1:18999 SYNCPLAY_TEST_MEDIA=/dir/with/test.mp4 cargo test live -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn live_untrusted_url_prompts_and_local_file_plays() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let server = std::env::var("SYNCPLAY_TEST_SERVER").expect("SYNCPLAY_TEST_SERVER");
        let media = std::env::var("SYNCPLAY_TEST_MEDIA").expect("SYNCPLAY_TEST_MEDIA");
        let (host, port) = server.rsplit_once(':').unwrap();
        let ini =
            std::env::temp_dir().join(format!("syncplay-rs-test-{}.ini", rand::random::<u32>()));
        std::fs::write(
            &ini,
            "[client_settings]\ntrusteddomains = ['youtube.com']\n",
        )
        .unwrap();
        let cfg = Config {
            path: ini.clone(),
            host: host.into(),
            port: port.parse().unwrap(),
            name: "rs-test".into(),
            room: "rs-testroom".into(),
            player_path: "mpv".into(),
            player_args: vec![
                "--force-window=no".into(),
                "--vo=null".into(),
                "--ao=null".into(),
            ],
            media_search_directories: vec![media.clone()],
            trusted_domains: vec!["youtube.com".into()],
            ..Config::default()
        };
        let view = Arc::new(Mutex::new(View::default()));
        let (tx, rx) = mpsc::unbounded_channel();
        let core = tokio::spawn(run(
            cfg,
            Startup::default(),
            view.clone(),
            eframe::egui::Context::default(),
            rx,
        ));

        async fn wait_for(view: &Arc<Mutex<View>>, what: &str, f: impl Fn(&View) -> bool) {
            let start = Instant::now();
            for _ in 0..300 {
                if f(&view.lock().unwrap()) {
                    let v = view.lock().unwrap();
                    eprintln!(
                        "  ok after {:.1}s: {what} (pos {:.1}, paused {})",
                        start.elapsed().as_secs_f64(),
                        v.position,
                        v.paused
                    );
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let v = view.lock().unwrap();
            for l in &v.log {
                eprintln!("[{}] {:?} {}", l.time, l.kind, l.text);
            }
            panic!("timed out waiting for: {what}");
        }
        wait_for(&view, "connected", |v| v.connected).await;

        // A second, raw-protocol user in the same room.
        let bob = tokio::net::TcpStream::connect((host, port.parse::<u16>().unwrap()))
            .await
            .unwrap();
        let (br, mut bw) = bob.into_split();
        let mut bob_lines = BufReader::new(br).lines();
        let hello = json!({"Hello": {"username": "bob", "room": {"name": "rs-testroom"}, "version": "1.2.255", "realversion": "1.7.6",
            "features": {"sharedPlaylists": true, "chat": true, "readiness": true, "featureList": true, "uiMode": "CLI"}}});
        bw.write_all(format!("{hello}\r\n").as_bytes())
            .await
            .unwrap();
        // Keep bob alive by answering State messages in the background.
        let (bob_out_tx, mut bob_out_rx) = mpsc::unbounded_channel::<Value>();
        let bob_seen = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen = bob_seen.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    line = bob_lines.next_line() => {
                        let Ok(Some(line)) = line else { break };
                        let v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                        if v.get("State").is_some() {
                            let mut reply = json!({"State": {"ping": {"latencyCalculation": v["State"]["ping"]["latencyCalculation"], "clientLatencyCalculation": now_epoch(), "clientRtt": 0}}});
                            // Acknowledge server-side ignoring like a real client, or the server drops our states.
                            if let Some(n) = v["State"]["ignoringOnTheFly"]["server"].as_i64() {
                                reply["State"]["ignoringOnTheFly"] = json!({"server": n});
                            }
                            if bw.write_all(format!("{reply}\r\n").as_bytes()).await.is_err() { break; }
                        }
                        seen.lock().unwrap().push(v);
                    }
                    Some(out) = bob_out_rx.recv() => {
                        if bw.write_all(format!("{out}\r\n").as_bytes()).await.is_err() { break; }
                    }
                }
            }
        });
        wait_for(&view, "bob visible", |v| {
            v.users.iter().any(|u| u.name == "bob")
        })
        .await;

        // 1. Bob puts an untrusted URL + a local file in the playlist and selects the URL.
        let url = "https://example.com/some/video.mp4";
        bob_out_tx.send(json!({"Set": {"playlistChange": {"files": [url, "test.mp4", "missing-file.mkv"]}}})).unwrap();
        wait_for(&view, "playlist synced", |v| v.playlist.len() == 3).await;
        {
            let v = view.lock().unwrap();
            assert_eq!(
                v.playlist[0].state,
                ItemState::Untrusted("example.com".into())
            );
            assert_eq!(
                v.playlist[1].state,
                ItemState::Ok,
                "test.mp4 should resolve in media dir"
            );
            assert!(
                matches!(&v.playlist[2].state, ItemState::Blocked(why) if why.contains("media directories"))
            );
        }
        bob_out_tx
            .send(json!({"Set": {"playlistIndex": {"index": 0}}}))
            .unwrap();
        wait_for(&view, "trust prompt from bob", |v| {
            v.prompts
                .iter()
                .any(|p| p.url == url && p.by.as_deref() == Some("bob"))
        })
        .await;
        let prompt = view.lock().unwrap().prompts.front().cloned().unwrap();
        assert_eq!(prompt.domain, "example.com");
        assert!(
            prompt.reason.contains("not in your trusted domains"),
            "{}",
            prompt.reason
        );

        // 2. Trust it: saved to the ini, and mpv tries to open it (and we hear why it fails).
        tx.send(Cmd::PromptTrustAndPlay(prompt.id)).unwrap();
        wait_for(&view, "domain trusted", |v| {
            v.trusted_domains.contains(&"example.com".to_string())
        })
        .await;
        let saved = std::fs::read_to_string(&ini).unwrap();
        assert!(
            saved.contains("trusteddomains = ['youtube.com', 'example.com']"),
            "{saved}"
        );
        wait_for(&view, "load failure explained", |v| {
            v.log.iter().any(|l| {
                l.kind == LogKind::Error
                    && l.text.contains("Couldn't play")
                    && l.text.contains(url)
                    && l.text.contains("404")
            })
        })
        .await;

        // 3. Double-clicking the missing local file explains why.
        tx.send(Cmd::ActivatePlaylist(2)).unwrap();
        wait_for(&view, "missing file explained", |v| {
            v.log.iter().any(|l| {
                l.kind == LogKind::Error
                    && l.text.contains("missing-file.mkv")
                    && l.text.contains("media directories")
            })
        })
        .await;

        // 4. Double-clicking the local file plays it and tells the server/bob.
        tx.send(Cmd::ActivatePlaylist(1)).unwrap();
        wait_for(&view, "test.mp4 playing", |v| {
            v.now_playing.as_deref() == Some("test.mp4")
        })
        .await;
        for _ in 0..50 {
            let found = bob_seen.lock().unwrap().iter().any(|v| {
                v["Set"]["playlistIndex"]["index"] == json!(1)
                    && v["Set"]["playlistIndex"]["user"] == json!("rs-test")
            });
            if found {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            bob_seen
                .lock()
                .unwrap()
                .iter()
                .any(|v| v["Set"]["playlistIndex"]["index"] == json!(1)),
            "bob never saw the index change"
        );

        // 5. A manual double-click on a still-untrusted URL prompts with by = None.
        let url2 = "https://www.vimeo.com/123";
        tx.send(Cmd::AddToPlaylist(vec![url2.into()])).unwrap();
        wait_for(&view, "url2 added", |v| {
            v.playlist.iter().any(|p| p.name == url2)
        })
        .await;
        let idx = view
            .lock()
            .unwrap()
            .playlist
            .iter()
            .position(|p| p.name == url2)
            .unwrap();
        tx.send(Cmd::ActivatePlaylist(idx)).unwrap();
        wait_for(&view, "manual trust prompt", |v| {
            v.prompts
                .iter()
                .any(|p| p.url == url2 && p.by.is_none() && p.domain == "vimeo.com")
        })
        .await;

        // 6. Bob seeks to 10s and unpauses; our player must follow.
        bob_out_tx.send(json!({"State": {"playstate": {"position": 10.0, "paused": false, "doSeek": true}, "ping": {"clientLatencyCalculation": now_epoch(), "clientRtt": 0}}})).unwrap();
        wait_for(&view, "following bob's seek+unpause", |v| {
            !v.paused && v.position > 9.5 && v.position < 20.0
        })
        .await;
        bob_out_tx.send(json!({"State": {"playstate": {"position": 12.0, "paused": true}, "ping": {"clientLatencyCalculation": now_epoch(), "clientRtt": 0}}})).unwrap();
        wait_for(&view, "following bob's pause", |v| {
            v.paused && v.log.iter().any(|l| l.text.starts_with("bob paused at"))
        })
        .await;
        assert!(
            view.lock().unwrap().position < 20.0,
            "should have paused near 12s, not run to the end"
        );

        for l in &view.lock().unwrap().log {
            eprintln!("[{}] {:?} {}", l.time, l.kind, l.text);
        }
        tx.send(Cmd::Shutdown).unwrap();
        let _ = core.await;
        let _ = std::fs::remove_file(&ini);
    }

    /// Two syncplay-rs clients + a "CDN" that demands a Referer: the friend
    /// must get the video (with the shared referrer) and the shared subtitles
    /// without having been given anything but the playlist entry.
    /// `SYNCPLAY_TEST_SERVER=127.0.0.1:18999 SYNCPLAY_TEST_MEDIA=/dir/with/test.mp4 cargo test live_shared -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn live_shared_media_options_reach_friend() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let server = std::env::var("SYNCPLAY_TEST_SERVER").expect("SYNCPLAY_TEST_SERVER");
        let media = std::env::var("SYNCPLAY_TEST_MEDIA").expect("SYNCPLAY_TEST_MEDIA");
        let (host, port) = server.rsplit_once(':').unwrap();
        let video_bytes = Arc::new(std::fs::read(Path::new(&media).join("test.mp4")).unwrap());
        const REFERER: &str = "https://ref.example/";
        const VTT: &str = "WEBVTT\n\n00:00.000 --> 00:30.000\nhello from shared subs\n";

        // Strict "CDN": 403 for the video unless the Referer matches.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cdn = listener.local_addr().unwrap();
        let hits: Arc<Mutex<Vec<String>>> = Arc::default();
        let (hits2, video2) = (hits.clone(), video_bytes.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let (hits, video) = (hits2.clone(), video2.clone());
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let mut req = Vec::new();
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        req.extend_from_slice(&buf[..n]);
                    }
                    let req = String::from_utf8_lossy(&req).to_string();
                    let path = req.split_whitespace().nth(1).unwrap_or("").to_string();
                    let referer = req
                        .lines()
                        .find_map(|l| {
                            l.strip_prefix("Referer: ")
                                .or_else(|| l.strip_prefix("referer: "))
                        })
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let (status, ctype, body): (&str, &str, Vec<u8>) = match path.as_str() {
                        "/video.mp4" if referer == REFERER => {
                            ("200 OK", "video/mp4", (*video).clone())
                        }
                        "/video.mp4" => ("403 Forbidden", "text/plain", b"no referer".to_vec()),
                        "/sub.vtt" => ("200 OK", "text/vtt", VTT.as_bytes().to_vec()),
                        _ => ("404 Not Found", "text/plain", b"nope".to_vec()),
                    };
                    hits.lock()
                        .unwrap()
                        .push(format!("{path} {status} referer={referer}"));
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    if !req.starts_with("HEAD") {
                        let _ = sock.write_all(&body).await;
                    }
                });
            }
        });

        let video_url = format!("http://{cdn}/video.mp4");
        let sub_url = format!("http://{cdn}/sub.vtt");
        let room = format!("share-{}", rand::random::<u32>());
        let mk_cfg = |name: &str| {
            let ini = std::env::temp_dir().join(format!(
                "syncplay-rs-test-{name}-{}.ini",
                rand::random::<u32>()
            ));
            std::fs::write(&ini, "").unwrap();
            Config {
                path: ini,
                host: host.into(),
                port: port.parse().unwrap(),
                name: name.into(),
                room: room.clone(),
                player_path: "mpv".into(),
                player_args: vec![
                    "--force-window=no".into(),
                    "--vo=null".into(),
                    "--ao=null".into(),
                ],
                trusted_domains: vec!["127.0.0.1".into()],
                ..Config::default()
            }
        };

        async fn wait_for(view: &Arc<Mutex<View>>, what: &str, f: impl Fn(&View) -> bool) {
            for _ in 0..300 {
                if f(&view.lock().unwrap()) {
                    eprintln!("  ok: {what}");
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            for l in &view.lock().unwrap().log {
                eprintln!("[{}] {:?} {}", l.time, l.kind, l.text);
            }
            panic!("timed out waiting for: {what}");
        }

        // The friend joins first and has nothing but the room.
        let friend_view = Arc::new(Mutex::new(View::default()));
        let (ftx, frx) = mpsc::unbounded_channel();
        let friend = tokio::spawn(run(
            mk_cfg("friend"),
            Startup::default(),
            friend_view.clone(),
            eframe::egui::Context::default(),
            frx,
        ));
        wait_for(&friend_view, "friend connected", |v| v.connected).await;

        // alice opens it the way ani-cli does: URL + per-file mpv options.
        let args: Vec<String> = vec![
            format!("--sub-file={sub_url}"),
            format!("--referrer={REFERER}"),
            "--force-media-title=Show Episode 1".into(),
        ];
        let (opts, _rest, warnings) = MediaOpts::extract_from_args(&args);
        assert!(warnings.is_empty());
        let alice_view = Arc::new(Mutex::new(View::default()));
        let (atx, arx) = mpsc::unbounded_channel();
        let alice = tokio::spawn(run(
            mk_cfg("alice"),
            Startup {
                file: Some(video_url.clone()),
                media_opts: opts,
                warnings: vec![],
            },
            alice_view.clone(),
            eframe::egui::Context::default(),
            arx,
        ));
        wait_for(&alice_view, "alice playing", |v| {
            v.now_playing.as_deref() == Some(video_url.as_str())
        })
        .await;
        wait_for(&friend_view, "friend playing alice's link", |v| {
            v.now_playing.as_deref() == Some(video_url.as_str())
        })
        .await;
        wait_for(&friend_view, "friend got alice's subtitles", |v| {
            v.log
                .iter()
                .any(|l| l.text.contains("subtitle track(s) shared by alice"))
        })
        .await;
        {
            let v = friend_view.lock().unwrap();
            let row = v.playlist.iter().find(|r| r.name == video_url).unwrap();
            assert!(
                row.extras
                    .as_deref()
                    .is_some_and(|e| e.contains("Shared by alice") && e.contains("referrer")),
                "{:?}",
                row.extras
            );
            assert!(
                !v.log.iter().any(|l| l.kind == LogKind::Error),
                "friend logged errors"
            );
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let hits_all = hits.clone();
        fn hits_after(all: &Arc<Mutex<Vec<String>>>, n: usize) -> Vec<String> {
            all.lock().unwrap()[n..].to_vec()
        }
        let hits = hits.lock().unwrap().clone();
        for h in &hits {
            eprintln!("  cdn: {h}");
        }
        let ok_video = hits
            .iter()
            .filter(|h| h.starts_with("/video.mp4 200"))
            .count();
        let subs = hits
            .iter()
            .filter(|h| h.starts_with("/sub.vtt 200"))
            .count();
        assert!(
            ok_video >= 2,
            "both clients should fetch the video with the referrer"
        );
        assert!(subs >= 2, "both clients should fetch the subtitles");
        assert!(
            !hits.iter().any(|h| h.contains("403")),
            "nobody should hit the CDN without the referrer"
        );

        // A latecomer joins after playback started: options come via the user list.
        let late_view = Arc::new(Mutex::new(View::default()));
        let (ltx, lrx) = mpsc::unbounded_channel();
        let late = tokio::spawn(run(
            mk_cfg("late"),
            Startup::default(),
            late_view.clone(),
            eframe::egui::Context::default(),
            lrx,
        ));
        wait_for(&late_view, "latecomer playing alice's link", |v| {
            v.now_playing.as_deref() == Some(video_url.as_str())
        })
        .await;
        wait_for(&late_view, "latecomer got the subtitles", |v| {
            v.log
                .iter()
                .any(|l| l.text.contains("subtitle track(s) shared by"))
        })
        .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let late_hits = hits_after(&hits_all, hits.len());
        eprintln!("  latecomer cdn hits: {late_hits:?}");
        assert!(
            late_hits.iter().any(|h| h.starts_with("/video.mp4 200")),
            "latecomer must get the video with the referrer"
        );
        assert!(
            late_hits.iter().any(|h| h.starts_with("/sub.vtt 200")),
            "latecomer must get the subtitles"
        );

        let _ = atx.send(Cmd::Shutdown);
        let _ = ftx.send(Cmd::Shutdown);
        let _ = ltx.send(Cmd::Shutdown);
        let _ = alice.await;
        let _ = friend.await;
        let _ = late.await;
    }
}
