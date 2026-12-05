//! Drives mpv over its JSON IPC (Unix socket, or named pipe on Windows).
//!
//! Unlike the official client, which only repeats a handful of hard-coded
//! log lines, every load failure is reported back with mpv's own reason.

use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use crate::config::ChatOutputMode;
use crate::media_opts::MediaOpts;

pub enum MpvEvent {
    /// mpv is up and its IPC connection is ready.
    Started(Mpv),
    StartFailed(String),
    Paused(bool),
    Position(f64),
    Duration(f64),
    Eof(bool),
    /// A file finished loading. `path` is what we passed to loadfile.
    FileLoaded {
        path: String,
        filename: String,
        duration: f64,
    },
    /// Loading or playback of a file failed.
    LoadFailed {
        path: String,
        reason: String,
    },
    /// A subtitle couldn't be added (bad URL, server refused, ...).
    SubAddFailed {
        url: String,
        error: String,
    },
    /// A chat message typed into mpv's own chat prompt.
    ChatInput(String),
    /// mpv is gone. `closed_by_user` = it quit normally (window closed).
    Exited {
        message: String,
        closed_by_user: bool,
    },
}

const SEP: &str = "\u{1f}";

/// The in-player chat script (Enter to type, messages listed on screen).
const CHAT_SCRIPT: &str = include_str!("syncplay_rs_chat.lua");
/// mpv names a script after its file, so this also sets the
/// `script-binding` and `script-opts` prefix (`syncplay_rs_chat`).
const CHAT_SCRIPT_FILE: &str = "syncplay_rs_chat.lua";
const REQ_FILE_INFO: u64 = 1;
const REQ_VERSION: u64 = 2;
const REQ_SUB_ADD_FIRST: u64 = 1000;

/// State shared between command senders and the IPC reader.
#[derive(Default)]
struct IpcState {
    /// (major, minor) from `mpv-version`, once known.
    version: Option<(u32, u32)>,
    sub_requests: HashMap<u64, String>,
    next_request: u64,
}

/// mpv's `%len%value` quoting for option-list values (handles commas etc.).
fn quote_opt(value: &str) -> String {
    format!("%{}%{}", value.len(), value)
}

fn parse_version(s: &str) -> Option<(u32, u32)> {
    // e.g. "mpv 0.41.0", "mpv v0.38.0-dirty"
    let v = s.split_whitespace().nth(1)?.trim_start_matches('v');
    let mut it = v.split(['.', '-', '+']);
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

#[derive(Clone)]
pub struct Mpv {
    tx: mpsc::UnboundedSender<Value>,
    /// The path most recently requested via loadfile.
    current_load: Arc<Mutex<Option<String>>>,
    state: Arc<Mutex<IpcState>>,
    /// The chat script got loaded (it's left out only if it couldn't be
    /// written to disk).
    chat_script: bool,
    /// Chat goes to the chat script's display rather than `show-text`.
    /// Shared by clones, so `set_chat` on any of them counts.
    chat_output: Arc<AtomicBool>,
}

impl Mpv {
    fn command(&self, args: Value) {
        let _ = self.tx.send(json!({ "command": args }));
    }

    /// Loads `path`, applying `opts` to this file only (mpv resets
    /// per-file options when the next file starts). Subtitles are added
    /// separately with `sub_add` once the file is loaded.
    pub fn load_file(&self, path: &str, opts: &MediaOpts) {
        *self.current_load.lock().unwrap() = Some(path.to_string());
        let mut per_file = Vec::new();
        if let Some(r) = &opts.referrer {
            per_file.push(format!("referrer={}", quote_opt(r)));
        }
        if let Some(ua) = &opts.user_agent {
            per_file.push(format!("user-agent={}", quote_opt(ua)));
        }
        if let Some(t) = &opts.title {
            per_file.push(format!("force-media-title={}", quote_opt(t)));
        }
        if per_file.is_empty() {
            self.command(json!(["loadfile", path, "replace"]));
            return;
        }
        let options = per_file.join(",");
        // mpv 0.38 inserted an `index` argument before the options.
        let old_api = self
            .state
            .lock()
            .unwrap()
            .version
            .is_some_and(|v| v < (0, 38));
        if old_api {
            self.command(json!(["loadfile", path, "replace", options]));
        } else {
            self.command(json!(["loadfile", path, "replace", -1, options]));
        }
    }

    /// Adds an external subtitle (URL or path) to the current file.
    /// Failures come back as `MpvEvent::SubAddFailed`.
    pub fn sub_add(&self, url: &str, select: bool) {
        let id = {
            let mut st = self.state.lock().unwrap();
            let id = REQ_SUB_ADD_FIRST + st.next_request;
            st.next_request += 1;
            st.sub_requests.insert(id, url.to_string());
            id
        };
        let flag = if select { "select" } else { "auto" };
        let _ = self
            .tx
            .send(json!({ "command": ["sub-add", url, flag], "request_id": id }));
    }

    pub fn set_paused(&self, paused: bool) {
        self.command(json!(["set_property", "pause", paused]));
    }

    pub fn seek(&self, position: f64) {
        self.command(json!(["set_property", "time-pos", position.max(0.0)]));
    }

    pub fn set_speed(&self, speed: f64) {
        self.command(json!(["set_property", "speed", speed]));
    }

    pub fn osd(&self, text: &str, millis: u64) {
        // JSON IPC commands don't expand `${...}`, so text shows as given.
        self.command(json!(["show-text", text, millis]));
    }

    /// Shows a chat message in mpv: in the chat display when the chat
    /// script is loaded and chat output is on, otherwise as plain OSD text.
    pub fn chat(&self, from: &str, text: &str) {
        if self.chat_script && self.chat_output.load(Ordering::Relaxed) {
            self.command(json!([
                "script-message",
                "syncplay-rs-chat-show",
                from,
                text
            ]));
        } else {
            self.osd(&format!("<{from}> {text}"), 4000);
        }
    }

    /// Switches the chat script between chatroom and scrolling output.
    pub fn set_chat(&self, chat: ChatOptions) {
        self.chat_output.store(chat.output, Ordering::Relaxed);
        let yes_no = |b: bool| if b { "yes" } else { "no" };
        self.command(json!([
            "script-message",
            "syncplay-rs-chat-config",
            yes_no(chat.input),
            yes_no(chat.output),
            chat.mode.as_str()
        ]));
    }

    pub fn quit(&self) {
        self.command(json!(["quit"]));
    }
}

fn ipc_path() -> String {
    let id: u64 = rand::random();
    if cfg!(windows) {
        format!(r"\\.\pipe\syncplay-rs-{id:x}")
    } else {
        std::env::temp_dir()
            .join(format!("syncplay-rs-{id:x}.sock"))
            .to_string_lossy()
            .into_owned()
    }
}

/// When launched from a desktop environment (Finder, Explorer), PATH is
/// often minimal and mpv's ytdl_hook can't find yt-dlp. Add the usual spots.
fn augmented_path() -> Option<std::ffi::OsString> {
    let current = std::env::var_os("PATH").unwrap_or_default();
    let mut paths: Vec<_> = std::env::split_paths(&current).collect();
    let extra: &[&str] = if cfg!(target_os = "macos") {
        &["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"]
    } else if cfg!(unix) {
        &["/usr/local/bin", "/usr/bin"]
    } else {
        &[]
    };
    for e in extra {
        let p = std::path::PathBuf::from(e);
        if !paths.contains(&p) {
            paths.push(p);
        }
    }
    if let Some(home) = dirs::home_dir() {
        let local = home.join(".local/bin");
        if !paths.contains(&local) {
            paths.push(local);
        }
    }
    std::env::join_paths(paths).ok()
}

/// If `player_path` names a location (not a bare command) where nothing
/// exists, returns its file name so it can be looked up on `PATH` instead.
pub fn path_fallback(player_path: &str) -> Option<String> {
    let path = std::path::Path::new(player_path);
    if path.components().count() < 2 || path.exists() {
        return None;
    }
    Some(path.file_name()?.to_str()?.to_string())
}

/// Writes the chat script where mpv can load it. It's written under a
/// temporary name and then renamed, so another running syncplay-rs never
/// sees half a file.
fn install_chat_script() -> std::io::Result<std::path::PathBuf> {
    let dir = dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("syncplay-rs");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(CHAT_SCRIPT_FILE);
    if std::fs::read_to_string(&path).is_ok_and(|s| s == CHAT_SCRIPT) {
        return Ok(path);
    }
    let tmp = dir.join(format!("{CHAT_SCRIPT_FILE}.{:x}", rand::random::<u64>()));
    std::fs::write(&tmp, CHAT_SCRIPT)?;
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(path)
}

/// What the in-player chat may do (`chatInputEnabled`,
/// `chatOutputEnabled` and `chatOutputMode` in syncplay.ini).
#[derive(Clone, Copy, Debug)]
pub struct ChatOptions {
    pub input: bool,
    pub output: bool,
    pub mode: ChatOutputMode,
}

pub async fn spawn(
    player_path: &str,
    user_args: &[String],
    chat: ChatOptions,
    events: mpsc::UnboundedSender<MpvEvent>,
) -> Result<Mpv> {
    let ipc = ipc_path();
    // Loaded even with chat off, so it can be turned on while mpv runs.
    let chat_script = match install_chat_script() {
        Ok(p) => Some(p),
        Err(e) => {
            eprintln!("in-player chat unavailable, couldn't write its mpv script: {e}");
            None
        }
    };
    let mut cmd = Command::new(player_path);
    cmd.arg(format!("--input-ipc-server={ipc}"))
        .args([
            "--force-window=yes",
            "--idle=yes",
            "--keep-open=always",
            "--keep-open-pause=yes",
            "--hr-seek=always",
            "--input-terminal=no",
            "--pause=yes",
            "--title=Syncplay-rs: ${filename}",
        ])
        .args(user_args);
    if let Some(script) = &chat_script {
        // After the user's arguments, so their own --script-opts can't drop ours.
        let yes_no = |b: bool| if b { "yes" } else { "no" };
        cmd.arg(format!("--script={}", script.display()))
            .arg(format!(
                "--script-opts-append=syncplay_rs_chat-input={}",
                yes_no(chat.input)
            ))
            .arg(format!(
                "--script-opts-append=syncplay_rs_chat-output={}",
                yes_no(chat.output)
            ))
            .arg(format!(
                "--script-opts-append=syncplay_rs_chat-mode={}",
                chat.mode.as_str()
            ));
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(p) = augmented_path() {
        cmd.env("PATH", p);
    }
    cmd.env_remove("TERM");
    let mut child = cmd.spawn().with_context(|| {
        format!(
            "could not start mpv at '{player_path}' (is it installed and is the player path right?)"
        )
    })?;

    let stderr_tail = Arc::new(Mutex::new(VecDeque::<String>::new()));
    if let Some(stderr) = child.stderr.take() {
        let tail = stderr_tail.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                let mut t = tail.lock().unwrap();
                t.push_back(l);
                if t.len() > 15 {
                    t.pop_front();
                }
            }
        });
    }

    let stream = connect_ipc(&ipc, &mut child).await?;
    let (r, mut w) = tokio::io::split(stream);
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let current_load = Arc::new(Mutex::new(None));
    let state = Arc::new(Mutex::new(IpcState::default()));
    let mpv = Mpv {
        tx: tx.clone(),
        current_load: current_load.clone(),
        state: state.clone(),
        chat_script: chat_script.is_some(),
        chat_output: Arc::new(AtomicBool::new(chat.output)),
    };

    tokio::spawn(async move {
        let debug = std::env::var_os("SYNCPLAY_RS_DEBUG").is_some();
        while let Some(v) = rx.recv().await {
            if debug {
                eprintln!("mpv >> {v}");
            }
            if w.write_all(format!("{v}\n").as_bytes()).await.is_err() {
                break;
            }
        }
    });

    for (i, prop) in ["pause", "time-pos", "duration", "eof-reached"]
        .iter()
        .enumerate()
    {
        let _ = tx.send(json!({ "command": ["observe_property", i + 10, prop] }));
    }
    let _ = tx.send(json!({ "command": ["request_log_messages", "warn"] }));
    let _ =
        tx.send(json!({ "command": ["get_property", "mpv-version"], "request_id": REQ_VERSION }));

    tokio::spawn(read_loop(
        r,
        tx,
        events,
        current_load,
        state,
        child,
        stderr_tail,
    ));
    Ok(mpv)
}

#[cfg(unix)]
async fn connect_ipc(path: &str, child: &mut Child) -> Result<Box<dyn IpcStream>> {
    // Generous: the first launch of a new mpv.app can be slow while macOS verifies it.
    for _ in 0..300 {
        if let Ok(s) = tokio::net::UnixStream::connect(path).await {
            let _ = std::fs::remove_file(path);
            return Ok(Box::new(s));
        }
        if let Ok(Some(status)) = child.try_wait() {
            bail!("mpv exited immediately ({status}). Check the player path and arguments.");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!("mpv started but its IPC socket never appeared at {path}")
}

#[cfg(windows)]
async fn connect_ipc(path: &str, child: &mut Child) -> Result<Box<dyn IpcStream>> {
    use tokio::net::windows::named_pipe::ClientOptions;
    // Generous: the first launch of a new mpv.app can be slow while macOS verifies it.
    for _ in 0..300 {
        if let Ok(s) = ClientOptions::new().open(path) {
            return Ok(Box::new(s));
        }
        if let Ok(Some(status)) = child.try_wait() {
            bail!("mpv exited immediately ({status}). Check the player path and arguments.");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!("mpv started but its IPC pipe never appeared at {path}")
}

trait IpcStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> IpcStream for T {}

/// Warning/error lines mpv logged since the current load started, used to
/// explain a failed load.
#[derive(Default)]
struct LoadDiagnostics {
    lines: Vec<String>,
}

impl LoadDiagnostics {
    fn push(&mut self, prefix: &str, text: &str) {
        let line = format!("[{prefix}] {text}");
        if !text.is_empty() && !self.lines.contains(&line) && self.lines.len() < 200 {
            self.lines.push(line);
        }
    }

    /// The most specific lines: concrete errors first, generic wrappers last.
    fn relevant(&self) -> Vec<&str> {
        let generic = |l: &str| {
            let l = l.to_lowercase();
            l.contains("unexpected error occurred")
                || l.contains("opening failed or was aborted")
                || l.starts_with("[ytdl_hook] stderr:")
                || l.starts_with("[ytdl_hook] stdout:")
                || l.starts_with("[ytdl_hook] status:")
                || l.starts_with("[ytdl_hook] reason:")
        };
        let mut specific: Vec<&str> = self
            .lines
            .iter()
            .map(String::as_str)
            .filter(|l| !generic(l))
            .collect();
        if specific.is_empty() {
            specific = self.lines.iter().map(String::as_str).collect();
        }
        let n = specific.len();
        specific.into_iter().skip(n.saturating_sub(3)).collect()
    }
}

async fn read_loop(
    r: tokio::io::ReadHalf<Box<dyn IpcStream>>,
    tx: mpsc::UnboundedSender<Value>,
    events: mpsc::UnboundedSender<MpvEvent>,
    current_load: Arc<Mutex<Option<String>>>,
    state: Arc<Mutex<IpcState>>,
    mut child: Child,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
) {
    let mut lines = BufReader::new(r).lines();
    let mut diag = LoadDiagnostics::default();
    let debug = std::env::var_os("SYNCPLAY_RS_DEBUG").is_some();
    while let Ok(Some(line)) = lines.next_line().await {
        if debug {
            eprintln!("mpv << {line}");
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match v.get("request_id").and_then(Value::as_u64) {
            Some(REQ_VERSION) => {
                let version = v["data"].as_str().and_then(parse_version);
                state.lock().unwrap().version = version;
                continue;
            }
            Some(id) if id >= REQ_SUB_ADD_FIRST => {
                let url = state.lock().unwrap().sub_requests.remove(&id);
                let error = v["error"].as_str().unwrap_or("success");
                if let (Some(url), false) = (url, error == "success") {
                    let _ = events.send(MpvEvent::SubAddFailed {
                        url,
                        error: error.to_string(),
                    });
                }
                continue;
            }
            _ => {}
        }
        if v.get("request_id").and_then(Value::as_u64) == Some(REQ_FILE_INFO) {
            if let Some(s) = v["data"].as_str() {
                let mut parts = s.split(SEP);
                let path = parts.next().unwrap_or_default().to_string();
                let filename = parts.next().unwrap_or_default().to_string();
                let duration = parts.next().and_then(|d| d.parse().ok()).unwrap_or(0.0);
                let requested = current_load.lock().unwrap().clone();
                let path = requested.filter(|r| same_load(r, &path)).unwrap_or(path);
                let _ = events.send(MpvEvent::FileLoaded {
                    path,
                    filename,
                    duration,
                });
            }
            continue;
        }
        match v["event"].as_str() {
            Some("property-change") => {
                let data = &v["data"];
                let ev = match v["name"].as_str() {
                    Some("pause") => data.as_bool().map(MpvEvent::Paused),
                    Some("time-pos") => data.as_f64().map(MpvEvent::Position),
                    Some("duration") => data.as_f64().map(MpvEvent::Duration),
                    Some("eof-reached") => data.as_bool().map(MpvEvent::Eof),
                    _ => None,
                };
                if let Some(ev) = ev {
                    let _ = events.send(ev);
                }
            }
            Some("start-file") => diag.lines.clear(),
            // `script-message` from the chat script reaches IPC clients too.
            Some("client-message") => {
                if let Some([kind, text]) = v["args"].as_array().map(Vec::as_slice)
                    && kind.as_str() == Some("syncplay-rs-chat-send")
                    && let Some(text) = text.as_str()
                {
                    let _ = events.send(MpvEvent::ChatInput(text.to_string()));
                }
            }
            Some("file-loaded") => {
                let text = format!("${{path}}{SEP}${{filename}}{SEP}${{=duration:0}}");
                let _ = tx
                    .send(json!({ "command": ["expand-text", text], "request_id": REQ_FILE_INFO }));
            }
            Some("end-file") if v["reason"].as_str() == Some("error") => {
                let path = current_load.lock().unwrap().clone().unwrap_or_default();
                let file_error = v["file_error"].as_str().unwrap_or("unknown error");
                let reason = explain_load_failure(&path, file_error, &diag.relevant());
                let _ = events.send(MpvEvent::LoadFailed { path, reason });
            }
            Some("log-message") => {
                let level = v["level"].as_str().unwrap_or("").to_string();
                let prefix = v["prefix"].as_str().unwrap_or("").to_string();
                let text = v["text"].as_str().unwrap_or("").trim().to_string();
                if matches!(level.as_str(), "error" | "fatal" | "warn") {
                    diag.push(&prefix, &text);
                }
            }
            _ => {}
        }
    }
    let status = child.wait().await.ok();
    let tail: Vec<String> = stderr_tail.lock().unwrap().iter().cloned().collect();
    let mut msg = match status {
        Some(s) if s.success() => "mpv was closed".to_string(),
        Some(s) => format!("mpv exited unexpectedly ({s})"),
        None => "lost connection to mpv".to_string(),
    };
    if !tail.is_empty() && !status.is_some_and(|s| s.success()) {
        msg.push_str(&format!(":\n{}", tail.join("\n")));
    }
    let closed_by_user = status.is_some_and(|s| s.success());
    let _ = events.send(MpvEvent::Exited {
        message: msg,
        closed_by_user,
    });
}

fn same_load(requested: &str, reported: &str) -> bool {
    requested == reported || requested.ends_with(reported) || reported.ends_with(requested)
}

fn explain_load_failure(path: &str, file_error: &str, log: &[&str]) -> String {
    let mut reason = format!("mpv could not open it ({file_error})");
    if !log.is_empty() {
        reason.push_str("\nmpv said:");
        for l in log {
            reason.push_str(&format!("\n  {l}"));
        }
    }
    let all = log.join("\n").to_lowercase();
    let hint = if all.contains("confirm you") && all.contains("not a bot")
        || all.contains("sign in to confirm")
    {
        Some(
            "YouTube wants a signed-in browser session (bot check). Let yt-dlp use your browser's cookies: add `ytdl-raw-options-append=cookies-from-browser=<browser>` (e.g. brave, firefox) to mpv.conf.",
        )
    } else if all.contains("page needs to be reloaded")
        || all.contains("challenge solving failed")
        || all.contains("nsig extraction failed")
    {
        Some(
            "YouTube rejected yt-dlp's request, which usually means your yt-dlp is older than YouTube's current player. Update yt-dlp (a newer one on your PATH takes precedence over a bundled one). If it's already current, pass browser cookies: `ytdl-raw-options-append=cookies-from-browser=<browser>` in mpv.conf.",
        )
    } else if all.contains("429") || all.contains("too many requests") {
        Some(
            "the site is rate-limiting you (HTTP 429). Wait a bit; for YouTube, passing browser cookies to yt-dlp (`ytdl-raw-options-append=cookies-from-browser=<browser>` in mpv.conf) usually avoids it.",
        )
    } else if all.contains("404") {
        Some(
            "the server says this file doesn't exist (HTTP 404). The link may be wrong or expired.",
        )
    } else if all.contains("403") || all.contains("forbidden") {
        Some(
            "the server refused access (HTTP 403). The link may have expired, or need a login/cookies.",
        )
    } else if all.contains("401") || all.contains("unauthorized") {
        Some("the site requires you to log in (HTTP 401).")
    } else if all.contains("youtube-dl failed: not found")
        || all.contains("youtube-dl failed: not found or not enough permissions")
    {
        Some(
            "yt-dlp isn't installed or isn't on PATH, so mpv can't resolve site links. Install it (e.g. `brew install yt-dlp`).",
        )
    } else if all.contains("too old")
        || all.contains("please update")
        || all.contains("unsupported url") && all.contains("youtube")
    {
        Some("your yt-dlp is probably outdated. Update it (`yt-dlp -U` or your package manager).")
    } else if all.contains("unsupported url") {
        Some("yt-dlp doesn't know how to extract video from this site.")
    } else if all.contains("certificate") || all.contains("ssl") || all.contains("tls") {
        Some("there was a TLS/certificate problem talking to the site.")
    } else if all.contains("resolve")
        || all.contains("name or service not known")
        || all.contains("nodename nor servname")
    {
        Some(
            "the site's domain name couldn't be resolved. Check the URL and your internet connection.",
        )
    } else if all.contains("timed out") || all.contains("timeout") {
        Some("the connection timed out.")
    } else if !crate::trust::is_url(path)
        && (all.contains("no such file") || file_error.contains("no such file"))
    {
        Some("the file doesn't exist at that path anymore.")
    } else if file_error.contains("unrecognized") || all.contains("failed to recognize file format")
    {
        Some("this isn't a media file mpv understands.")
    } else {
        None
    };
    if let Some(h) = hint {
        reason.push_str(&format!("\nLikely cause: {h}"));
    }
    reason
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_and_quoting() {
        assert_eq!(parse_version("mpv 0.41.0"), Some((0, 41)));
        assert_eq!(parse_version("mpv v0.37.0-dirty"), Some((0, 37)));
        assert_eq!(parse_version("garbage"), None);
        assert_eq!(quote_opt("a,b=c"), "%5%a,b=c");
    }

    #[test]
    fn diagnostics_prefer_specific_lines() {
        let mut d = LoadDiagnostics::default();
        d.push("ffmpeg", "https: HTTP error 404 Not Found");
        d.push(
            "ytdl_hook",
            "ERROR: [generic] video: Unable to download webpage: HTTP Error 404: Not Found",
        );
        d.push("ytdl_hook", "youtube-dl failed: unexpected error occurred");
        let rel = d.relevant();
        assert_eq!(rel.len(), 2);
        let why = explain_load_failure("https://example.com/v.mp4", "loading failed", &rel);
        assert!(why.contains("HTTP 404"), "{why}");
        assert!(!why.contains("yt-dlp isn't installed"), "{why}");
    }

    #[test]
    fn youtube_bot_check_hint() {
        let log = [
            "[ytdl_hook] ERROR: [youtube] s4utylnQii0: Sign in to confirm you\u{2019}re not a bot. Use --cookies-from-browser or --cookies for the authentication.",
            "[ffmpeg] https: HTTP error 429 Too Many Requests",
        ];
        let why = explain_load_failure("https://youtu.be/s4utylnQii0", "loading failed", &log);
        assert!(why.contains("cookies-from-browser"), "{why}");
        assert!(why.contains("bot check"), "{why}");
    }

    #[test]
    fn youtube_reload_page_hint() {
        let log = ["[ytdl_hook] ERROR: [youtube] O8yWDJDyu70: The page needs to be reloaded."];
        let why = explain_load_failure(
            "https://youtu.be/O8yWDJDyu70",
            "unrecognized file format",
            &log,
        );
        assert!(why.contains("Update yt-dlp"), "{why}");
        assert!(!why.contains("isn't a media file"), "{why}");
    }

    #[test]
    fn missing_ytdl_hint() {
        let why = explain_load_failure(
            "https://x.com/v",
            "loading failed",
            &["[ytdl_hook] youtube-dl failed: not found or not enough permissions"],
        );
        assert!(why.contains("yt-dlp isn't installed"), "{why}");
    }

    #[test]
    fn stale_player_path_falls_back_to_its_name() {
        assert_eq!(
            path_fallback("/nix/store/gone-system-path/bin/mpv").as_deref(),
            Some("mpv")
        );
        assert_eq!(path_fallback("mpv"), None);
        let exe = std::env::current_exe().unwrap();
        assert_eq!(path_fallback(exe.to_str().unwrap()), None);
    }

    /// Needs mpv 0.38+ on PATH: `cargo test live_chat -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn live_chat_typed_in_mpv_comes_back() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let args = ["--no-config", "--vo=null", "--ao=null", "--force-window=no"].map(String::from);
        let chat = ChatOptions {
            input: true,
            output: true,
            mode: ChatOutputMode::Chatroom,
        };
        let mpv = spawn("mpv", &args, chat, tx).await.unwrap();
        assert!(mpv.chat_script);
        // Give mpv a moment to load the script before pressing keys.
        tokio::time::sleep(Duration::from_millis(700)).await;
        mpv.chat("alice", "hello");
        for key in ["ENTER", "h", "i", "ENTER"] {
            mpv.command(json!(["keypress", key]));
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        let got = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = rx.recv().await {
                if let MpvEvent::ChatInput(t) = ev {
                    return Some(t);
                }
            }
            None
        })
        .await;
        mpv.quit();
        assert_eq!(got.ok().flatten().as_deref(), Some("hi"));
    }
}
