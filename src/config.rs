//! Reads and writes the official Syncplay client's `syncplay.ini`, so both
//! clients share server settings, trusted domains, media directories, etc.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

#[derive(Debug, Clone)]
pub struct Config {
    pub path: PathBuf,
    pub host: String,
    pub port: u16,
    pub password: String,
    pub name: String,
    pub room: String,
    pub player_path: String,
    pub player_args: Vec<String>,
    pub slowdown_threshold: f64,
    pub rewind_threshold: f64,
    pub fastforward_threshold: f64,
    pub slow_on_desync: bool,
    pub rewind_on_desync: bool,
    pub fastforward_on_desync: bool,
    pub dont_slow_down_with_me: bool,
    pub filename_privacy_mode: String,
    pub filesize_privacy_mode: String,
    pub unpause_action: String,
    pub pause_on_leave: bool,
    pub ready_at_start: bool,
    pub media_search_directories: Vec<String>,
    pub shared_playlist_enabled: bool,
    pub loop_at_end_of_playlist: bool,
    pub loop_single_files: bool,
    pub autoplay_require_same_filenames: bool,
    pub only_switch_to_trusted_domains: bool,
    pub trusted_domains: Vec<String>,
    pub chat_input_enabled: bool,
    pub chat_output_enabled: bool,
    pub chat_output_mode: ChatOutputMode,
    pub check_for_updates_automatically: bool,
}

/// How chat shows in mpv (`chatOutputMode` in syncplay.ini).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChatOutputMode {
    /// A list in the bottom-left corner that fades out.
    #[default]
    Chatroom,
    /// Each message slides across the top of the screen.
    Scrolling,
}

impl ChatOutputMode {
    /// As syncplay.ini spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            ChatOutputMode::Chatroom => "Chatroom",
            ChatOutputMode::Scrolling => "Scrolling",
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            path: default_config_path(),
            host: "syncplay.pl".into(),
            port: 8999,
            password: String::new(),
            name: String::new(),
            room: String::new(),
            player_path: "mpv".into(),
            player_args: Vec::new(),
            slowdown_threshold: 1.5,
            rewind_threshold: 4.0,
            fastforward_threshold: 5.0,
            slow_on_desync: true,
            rewind_on_desync: true,
            fastforward_on_desync: true,
            dont_slow_down_with_me: false,
            filename_privacy_mode: "SendRaw".into(),
            filesize_privacy_mode: "SendRaw".into(),
            unpause_action: "IfOthersReady".into(),
            pause_on_leave: false,
            ready_at_start: false,
            media_search_directories: Vec::new(),
            shared_playlist_enabled: true,
            loop_at_end_of_playlist: false,
            loop_single_files: false,
            autoplay_require_same_filenames: true,
            only_switch_to_trusted_domains: true,
            trusted_domains: vec!["youtube.com".into(), "youtu.be".into()],
            chat_input_enabled: true,
            chat_output_enabled: true,
            chat_output_mode: ChatOutputMode::Chatroom,
            check_for_updates_automatically: true,
        }
    }
}

/// Same lookup order as Syncplay's ConfigurationGetter: `~/.syncplay` (or
/// `%APPDATA%\.syncplay` on Windows) if present, otherwise `syncplay.ini`
/// under `$XDG_CONFIG_HOME` (`~/.config`) or `%APPDATA%`.
pub fn default_config_path() -> PathBuf {
    if cfg!(windows) {
        let appdata = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| ".".into());
        for name in [".syncplay", "syncplay.ini"] {
            let p = appdata.join(name);
            if p.is_file() {
                return p;
            }
        }
        return appdata.join("syncplay.ini");
    }
    let home = dirs::home_dir().unwrap_or_else(|| ".".into());
    for name in [".syncplay", "syncplay.ini"] {
        let p = home.join(name);
        if p.is_file() {
            return p;
        }
    }
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    xdg.join("syncplay.ini")
}

type Ini = HashMap<String, HashMap<String, String>>;

fn parse_ini(text: &str) -> Ini {
    let mut ini: Ini = HashMap::new();
    let mut section = String::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].to_string();
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            ini.entry(section.clone())
                .or_default()
                .insert(k.trim().to_lowercase(), v.trim().replace("%%", "%"));
        }
    }
    ini
}

/// Parses a Python list-of-strings repr such as `['a', "b's"]`.
pub fn parse_py_str_list(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = s.trim().chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\'' && c != '"' {
            continue;
        }
        let quote = c;
        let mut item = String::new();
        while let Some(c) = chars.next() {
            match c {
                '\\' => {
                    if let Some(n) = chars.next() {
                        item.push(match n {
                            'n' => '\n',
                            't' => '\t',
                            other => other,
                        });
                    }
                }
                c if c == quote => break,
                c => item.push(c),
            }
        }
        out.push(item);
    }
    out
}

/// Formats a list the way Python's `str(list)` does, so the official client
/// can read it back.
pub fn format_py_str_list(items: &[String]) -> String {
    let parts: Vec<String> = items
        .iter()
        .map(|s| {
            if s.contains('\'') && !s.contains('"') {
                format!("\"{}\"", s.replace('\\', "\\\\"))
            } else {
                format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
            }
        })
        .collect();
    format!("[{}]", parts.join(", "))
}

/// Parses the `perplayerarguments` dict (`{'/path/mpv': ['--a', '--b']}`)
/// and returns the arguments for `player_path`.
fn parse_per_player_args(s: &str, player_path: &str) -> Vec<String> {
    let needle_single = format!("'{}'", player_path);
    let needle_double = format!("\"{}\"", player_path);
    let start = s.find(&needle_single).or_else(|| s.find(&needle_double));
    let Some(start) = start else {
        return Vec::new();
    };
    let rest = &s[start..];
    let (Some(open), Some(close)) = (rest.find('['), rest.find(']')) else {
        return Vec::new();
    };
    if close < open {
        return Vec::new();
    }
    parse_py_str_list(&rest[open..=close])
}

impl Config {
    pub fn load_from(path: PathBuf) -> Result<Config> {
        let mut cfg = Config {
            path: path.clone(),
            ..Config::default()
        };
        if !path.is_file() {
            return Ok(cfg);
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let ini = parse_ini(&text);
        let empty = HashMap::new();
        let server = ini.get("server_data").unwrap_or(&empty);
        let client = ini.get("client_settings").unwrap_or(&empty);

        let s = |m: &HashMap<String, String>, k: &str| {
            m.get(k).cloned().filter(|v| !v.is_empty() && v != "None")
        };
        let b = |k: &str, d: bool| client.get(k).map(|v| v == "True").unwrap_or(d);
        let f = |k: &str, d: f64| client.get(k).and_then(|v| v.parse().ok()).unwrap_or(d);

        if let Some(h) = s(server, "host") {
            // The official client allows "host:port" in the host field.
            if let Some((h2, p)) = h.rsplit_once(':').filter(|(_, p)| p.parse::<u16>().is_ok()) {
                cfg.host = h2.to_string();
                cfg.port = p.parse().unwrap();
            } else {
                cfg.host = h;
            }
        }
        if let Some(p) = s(server, "port").and_then(|p| p.parse().ok()) {
            cfg.port = p;
        }
        cfg.password = s(server, "password").unwrap_or_default();
        cfg.name = s(client, "name").unwrap_or_default();
        cfg.room = s(client, "room").unwrap_or_default();
        if let Some(p) = s(client, "playerpath") {
            cfg.player_path = p;
        }
        if let Some(ppa) = s(client, "perplayerarguments") {
            cfg.player_args = parse_per_player_args(&ppa, &cfg.player_path);
        }
        cfg.slowdown_threshold = f("slowdownthreshold", cfg.slowdown_threshold);
        cfg.rewind_threshold = f("rewindthreshold", cfg.rewind_threshold);
        cfg.fastforward_threshold = f("fastforwardthreshold", cfg.fastforward_threshold);
        cfg.slow_on_desync = b("slowondesync", cfg.slow_on_desync);
        cfg.rewind_on_desync = b("rewindondesync", cfg.rewind_on_desync);
        cfg.fastforward_on_desync = b("fastforwardondesync", cfg.fastforward_on_desync);
        cfg.dont_slow_down_with_me = b("dontslowdownwithme", cfg.dont_slow_down_with_me);
        if let Some(v) = s(client, "filenameprivacymode") {
            cfg.filename_privacy_mode = v;
        }
        if let Some(v) = s(client, "filesizeprivacymode") {
            cfg.filesize_privacy_mode = v;
        }
        if let Some(v) = s(client, "unpauseaction") {
            cfg.unpause_action = v;
        }
        cfg.pause_on_leave = b("pauseonleave", cfg.pause_on_leave);
        cfg.ready_at_start = b("readyatstart", cfg.ready_at_start);
        if let Some(v) = s(client, "mediasearchdirectories") {
            cfg.media_search_directories = parse_py_str_list(&v);
        }
        cfg.shared_playlist_enabled = b("sharedplaylistenabled", cfg.shared_playlist_enabled);
        cfg.loop_at_end_of_playlist = b("loopatendofplaylist", cfg.loop_at_end_of_playlist);
        cfg.loop_single_files = b("loopsinglefiles", cfg.loop_single_files);
        cfg.autoplay_require_same_filenames = b(
            "autoplayrequiresamefilenames",
            cfg.autoplay_require_same_filenames,
        );
        cfg.only_switch_to_trusted_domains = b(
            "onlyswitchtotrusteddomains",
            cfg.only_switch_to_trusted_domains,
        );
        if let Some(v) = client.get("trusteddomains") {
            cfg.trusted_domains = parse_py_str_list(v);
        }
        // The official client keeps these under [gui].
        let gui = ini.get("gui").unwrap_or(&empty);
        let g = |k: &str, d: bool| gui.get(k).map(|v| v == "True").unwrap_or(d);
        cfg.chat_input_enabled = g("chatinputenabled", cfg.chat_input_enabled);
        cfg.chat_output_enabled = g("chatoutputenabled", cfg.chat_output_enabled);
        if let Some(v) = gui.get("chatoutputmode") {
            cfg.chat_output_mode = match v.as_str() {
                "Scrolling" => ChatOutputMode::Scrolling,
                _ => ChatOutputMode::Chatroom,
            };
        }
        // Under [general]; "None" (never asked yet) counts as yes.
        cfg.check_for_updates_automatically = ini
            .get("general")
            .and_then(|s| s.get("checkforupdatesautomatically"))
            .is_none_or(|v| v != "False");
        Ok(cfg)
    }

    /// Persists `trusteddomains` into the ini file, touching only that line
    /// so everything else the official client wrote stays byte-for-byte.
    pub fn save_trusted_domains(&self) -> Result<()> {
        self.save_option(
            "client_settings",
            "trusteddomains",
            &format_py_str_list(&self.trusted_domains),
        )
    }

    /// Persists `mediasearchdirectories`, in the official client's format.
    pub fn save_media_search_directories(&self) -> Result<()> {
        self.save_option(
            "client_settings",
            "mediasearchdirectories",
            &format_py_str_list(&self.media_search_directories),
        )
    }

    /// Persists the connection fields edited in the UI.
    pub fn save_connection(&self) -> Result<()> {
        self.save_option("server_data", "host", &self.host)?;
        self.save_option("server_data", "port", &self.port.to_string())?;
        self.save_option("client_settings", "name", &self.name)?;
        self.save_option("client_settings", "room", &self.room)
    }

    pub fn save_option(&self, section: &str, key: &str, value: &str) -> Result<()> {
        let text = std::fs::read_to_string(&self.path).unwrap_or_default();
        let updated = set_ini_value(&text, section, key, &value.replace('%', "%%"));
        write_atomic(&self.path, &updated)
    }
}

fn write_atomic(path: &Path, contents: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("ini.tmp");
    std::fs::write(&tmp, contents)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn set_ini_value(text: &str, section: &str, key: &str, value: &str) -> String {
    let bom = if text.starts_with('\u{feff}') {
        "\u{feff}"
    } else {
        ""
    };
    let mut lines: Vec<String> = text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(String::from)
        .collect();
    let header = format!("[{section}]");
    let new_line = format!("{key} = {value}");

    let Some(sec_idx) = lines.iter().position(|l| l.trim() == header) else {
        if lines.last().is_some_and(|l| !l.trim().is_empty()) {
            lines.push(String::new());
        }
        lines.push(header);
        lines.push(new_line);
        return format!("{bom}{}\n", lines.join("\n"));
    };
    let sec_end = lines[sec_idx + 1..]
        .iter()
        .position(|l| l.trim().starts_with('['))
        .map(|i| sec_idx + 1 + i)
        .unwrap_or(lines.len());
    let existing = (sec_idx + 1..sec_end).find(|&i| {
        lines[i]
            .split_once('=')
            .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case(key))
    });
    match existing {
        Some(i) => lines[i] = new_line,
        None => {
            // Insert after the last non-blank line of the section.
            let mut at = sec_end;
            while at > sec_idx + 1 && lines[at - 1].trim().is_empty() {
                at -= 1;
            }
            lines.insert(at, new_line);
        }
    }
    format!("{bom}{}\n", lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn py_list_roundtrip() {
        let items = vec![
            "youtube.com".to_string(),
            "it's.com".to_string(),
            "a\\b".to_string(),
        ];
        assert_eq!(parse_py_str_list(&format_py_str_list(&items)), items);
        assert_eq!(parse_py_str_list("['a', 'b']"), vec!["a", "b"]);
        assert!(parse_py_str_list("[]").is_empty());
    }

    #[test]
    fn set_value_preserves_other_lines() {
        let text = "\u{feff}[server_data]\nhost = x\n\n[client_settings]\nname = me\ntrusteddomains = ['a']\n\n[gui]\nfoo = 1\n";
        let out = set_ini_value(text, "client_settings", "trusteddomains", "['a', 'b']");
        assert!(out.starts_with('\u{feff}'));
        assert!(out.contains("trusteddomains = ['a', 'b']"));
        assert!(out.contains("name = me"));
        assert!(out.contains("[gui]\nfoo = 1"));
        assert!(!out.contains("['a']\n"));
    }

    #[test]
    fn set_value_inserts_missing_key() {
        let out = set_ini_value(
            "[client_settings]\nname = me\n\n[gui]\n",
            "client_settings",
            "room",
            "r",
        );
        assert!(out.contains("name = me\nroom = r\n"));
    }

    #[test]
    fn chat_settings_come_from_gui_section() {
        let path =
            std::env::temp_dir().join(format!("syncplay-rs-test-{:x}.ini", rand::random::<u64>()));
        std::fs::write(
            &path,
            "[client_settings]\nname = me\n\n[gui]\nchatinputenabled = False\nchatoutputmode = Scrolling\n\n[general]\ncheckforupdatesautomatically = False\n",
        )
        .unwrap();
        let cfg = Config::load_from(path.clone()).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(!cfg.chat_input_enabled);
        assert!(cfg.chat_output_enabled);
        assert_eq!(cfg.chat_output_mode, ChatOutputMode::Scrolling);
        assert!(!cfg.check_for_updates_automatically);
    }

    #[test]
    fn per_player_args() {
        let s = "{'/opt/homebrew/bin/mpv': ['--ytdl-format=best', '--no-border']}";
        assert_eq!(
            parse_per_player_args(s, "/opt/homebrew/bin/mpv"),
            vec!["--ytdl-format=best", "--no-border"]
        );
        assert!(parse_per_player_args("{}", "mpv").is_empty());
    }
}
