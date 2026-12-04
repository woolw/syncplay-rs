//! Command line, compatible with the official client's common form:
//! `syncplay-rs [options] [file-or-url] [-- mpv-args...]`.

use std::path::Path;

use crate::config::Config;

#[derive(Debug, Default, PartialEq)]
pub struct Cli {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub name: Option<String>,
    pub room: Option<String>,
    pub password: Option<String>,
    pub player_path: Option<String>,
    /// File or URL to open (and add to the shared playlist) once connected.
    pub file: Option<String>,
    pub player_args: Vec<String>,
    /// Problems worth showing in the app's log (unknown flags etc.).
    pub warnings: Vec<String>,
}

pub enum Parsed {
    Run(Cli),
    Exit(String),
    /// `--update`: install the newest release, then exit.
    Update,
}

pub fn usage() -> String {
    format!(
        "syncplay-rs {}\n\
         \n\
         Usage: syncplay-rs [options] [file-or-url] [-- mpv-args...]\n\
         \n\
         Options (override syncplay.ini for this run only):\n\
         \x20 -a, --host HOST[:PORT]   Server to connect to\n\
         \x20 -n, --name NAME          Username\n\
         \x20 -r, --room ROOM          Room to join\n\
         \x20 -p, --password PASSWORD  Server password\n\
         \x20     --player-path PATH   mpv executable to use\n\
         \x20     --update             Update to the newest release and exit\n\
         \x20 -V, --version            Print the version\n\
         \x20 -h, --help               Print this help\n\
         \n\
         A file or URL given here is opened once connected and added to the room's\n\
         shared playlist if it isn't already in it. Everything after `--` is passed to mpv.\n",
        env!("CARGO_PKG_VERSION")
    )
}

fn split_host(value: &str) -> (String, Option<u16>) {
    let v = value.trim().trim_start_matches('[');
    match v.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() && !h.is_empty() => {
            (h.trim_end_matches(']').to_string(), p.parse().ok())
        }
        _ => (value.trim().trim_matches(['[', ']']).to_string(), None),
    }
}

pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Parsed {
    let mut cli = Cli::default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        if arg == "--" {
            cli.player_args.extend(it.by_ref());
            break;
        }
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        let takes_value = matches!(
            flag.as_str(),
            "-a" | "--host"
                | "-n"
                | "--name"
                | "-r"
                | "--room"
                | "-p"
                | "--password"
                | "--player-path"
        );
        let value = if takes_value {
            match inline.or_else(|| it.next()) {
                Some(v) => v,
                None => return Parsed::Exit(format!("error: {flag} needs a value\n\n{}", usage())),
            }
        } else {
            String::new()
        };
        match flag.as_str() {
            "-h" | "--help" => return Parsed::Exit(usage()),
            "--update" => return Parsed::Update,
            "-V" | "--version" => {
                return Parsed::Exit(format!("syncplay-rs {}\n", env!("CARGO_PKG_VERSION")));
            }
            "-a" | "--host" => {
                let (h, p) = split_host(&value);
                cli.host = Some(h);
                cli.port = p.or(cli.port);
            }
            "-n" | "--name" => cli.name = Some(value),
            "-r" | "--room" => cli.room = Some(value),
            "-p" | "--password" => cli.password = Some(value),
            "--player-path" => cli.player_path = Some(value),
            f if f.starts_with('-') && f.len() > 1 => {
                cli.warnings
                    .push(format!("Ignoring unknown command-line option '{arg}'."));
            }
            _ => {
                if cli.file.is_none() {
                    cli.file = Some(absolutize(&arg));
                } else {
                    cli.warnings.push(format!(
                        "Ignoring extra argument '{arg}' (only one file or URL is supported)."
                    ));
                }
            }
        }
    }
    Parsed::Run(cli)
}

/// Local paths become absolute so they still resolve after we start mpv.
fn absolutize(arg: &str) -> String {
    if crate::trust::is_url(arg) {
        return arg.to_string();
    }
    let p = Path::new(arg);
    if p.is_absolute() {
        return arg.to_string();
    }
    std::env::current_dir()
        .map(|d| d.join(p).to_string_lossy().into_owned())
        .unwrap_or_else(|_| arg.to_string())
}

impl Cli {
    /// Applies overrides to the in-memory config (never saved).
    pub fn apply(&self, cfg: &mut Config) {
        if let Some(h) = &self.host {
            cfg.host = h.clone();
        }
        if let Some(p) = self.port {
            cfg.port = p;
        }
        if let Some(n) = &self.name {
            cfg.name = n.clone();
        }
        if let Some(r) = &self.room {
            cfg.room = r.clone();
        }
        if let Some(p) = &self.password {
            cfg.password = p.clone();
        }
        if let Some(p) = &self.player_path {
            cfg.player_path = p.clone();
        }
        cfg.player_args.extend(self.player_args.iter().cloned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Cli {
        match parse(args.iter().map(|s| s.to_string())) {
            Parsed::Run(c) => c,
            Parsed::Exit(m) => panic!("unexpected exit: {m}"),
            Parsed::Update => panic!("unexpected --update"),
        }
    }

    #[test]
    fn ani_cli_style_invocation() {
        let c = run(&[
            "https://cdn.example.net/ep1.m3u8",
            "--",
            "--referrer=https://example.net/",
            "--force-media-title=Show Episode 1",
        ]);
        assert_eq!(c.file.as_deref(), Some("https://cdn.example.net/ep1.m3u8"));
        assert_eq!(
            c.player_args,
            vec![
                "--referrer=https://example.net/",
                "--force-media-title=Show Episode 1"
            ]
        );
        assert!(c.warnings.is_empty());
    }

    #[test]
    fn options() {
        let c = run(&[
            "-a",
            "syncplay.pl:8997",
            "--name=me",
            "-r",
            "+room:ABC",
            "--no-gui",
            "x.mkv",
            "y.mkv",
        ]);
        assert_eq!(c.host.as_deref(), Some("syncplay.pl"));
        assert_eq!(c.port, Some(8997));
        assert_eq!(c.name.as_deref(), Some("me"));
        assert_eq!(c.room.as_deref(), Some("+room:ABC"));
        assert!(c.file.as_deref().unwrap().ends_with("x.mkv"));
        assert!(Path::new(c.file.as_deref().unwrap()).is_absolute());
        assert_eq!(c.warnings.len(), 2);
    }

    #[test]
    fn host_without_port_and_exit_flags() {
        let c = run(&["--host", "example.org"]);
        assert_eq!((c.host.as_deref(), c.port), (Some("example.org"), None));
        assert!(matches!(parse(["--version".to_string()]), Parsed::Exit(_)));
        assert!(matches!(parse(["--update".to_string()]), Parsed::Update));
        assert!(
            matches!(parse(["-n".to_string()]), Parsed::Exit(m) if m.contains("needs a value"))
        );
    }
}
