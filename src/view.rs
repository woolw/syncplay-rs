//! State shared from the client core to the UI, and commands back.

use std::collections::VecDeque;

use crate::config::ChatOutputMode;

/// What the Settings tab edits. Each change is applied and saved to
/// syncplay.ini straight away.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Settings {
    /// Enter opens a chat prompt in mpv.
    pub chat_input: bool,
    /// Chat uses its own display in mpv; off, it shows as plain OSD text.
    pub chat_output: bool,
    pub chat_mode: ChatOutputMode,
    pub check_for_updates: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LogKind {
    Info,
    Warning,
    Error,
    Chat(String),
    Motd,
}

#[derive(Clone, Debug)]
pub struct LogLine {
    pub time: String,
    pub kind: LogKind,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct UserRow {
    pub name: String,
    pub room: String,
    pub file: Option<String>,
    pub duration: Option<f64>,
    pub ready: Option<bool>,
    pub controller: bool,
    pub is_me: bool,
    /// Filename differs from mine (same room only).
    pub differs: bool,
}

/// Whether a playlist entry can be switched to, and if not, why.
#[derive(Clone, Debug, PartialEq)]
pub enum ItemState {
    Ok,
    /// URL whose domain can be added to the trusted list.
    Untrusted(String),
    /// Can't be played automatically for another reason (shown verbatim).
    Blocked(String),
}

#[derive(Clone, Debug)]
pub struct PlaylistRow {
    pub name: String,
    pub current: bool,
    pub playing: bool,
    pub state: ItemState,
    /// Shared playback options (subtitles, referrer, ...), described.
    pub extras: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Prompt {
    pub id: u64,
    pub url: String,
    pub domain: String,
    pub reason: String,
    /// Who selected it: `None` for a double-click by you.
    pub by: Option<String>,
}

/// Where checking for and installing an update stands.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate,
    /// A newer release. `blocked` says why this copy can't install it itself.
    Available {
        version: String,
        blocked: Option<String>,
    },
    Installing(String),
    /// Installed; it starts with the next launch.
    Installed(String),
    Failed(String),
}

#[derive(Clone, Debug, Default)]
pub struct View {
    pub status: String,
    pub connected: bool,
    pub tls: Option<String>,
    pub server: String,
    pub username: String,
    pub room: String,
    pub users: Vec<UserRow>,
    pub log: Vec<LogLine>,
    pub playlist: Vec<PlaylistRow>,
    pub shared_playlists: bool,
    pub ready: Option<bool>,
    pub can_control: bool,
    pub player_running: bool,
    pub player_starting: bool,
    pub now_playing: Option<String>,
    pub position: f64,
    pub paused: bool,
    pub trusted_domains: Vec<String>,
    pub only_trusted: bool,
    pub media_dirs: Vec<String>,
    pub prompts: VecDeque<Prompt>,
    pub autoplay: bool,
    pub autoplay_threshold: u32,
    pub settings: Settings,
    pub update: UpdateState,
    pub log_version: u64,
}

#[derive(Debug)]
pub enum Cmd {
    Connect {
        host: String,
        port: u16,
        name: String,
        room: String,
        password: String,
    },
    Reconnect,
    JoinRoom(String),
    Chat(String),
    SetReady(bool),
    SetAutoplay(bool, u32),
    SetSettings(Settings),
    /// Double-click on a playlist entry.
    ActivatePlaylist(usize),
    /// Double-click on a user's file in the user list.
    ActivateUserFile(String),
    AddToPlaylist(Vec<String>),
    RemoveFromPlaylist(usize),
    MovePlaylistItem {
        from: usize,
        to: usize,
    },
    TrustDomain(String),
    SetTrustedDomains(Vec<String>, bool),
    SetMediaDirectories(Vec<String>),
    PromptTrustAndPlay(u64),
    PromptPlayOnce(u64),
    PromptDismiss(u64),
    CheckForUpdates,
    /// Install the release that `UpdateState::Available` named.
    InstallUpdate,
    RestartPlayer,
    Shutdown,
}
