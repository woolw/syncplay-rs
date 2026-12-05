# syncplay-rs

A [Syncplay](https://syncplay.pl) client written in Rust. It speaks the same
protocol as the official client (tested against Syncplay server 1.7.6), so you
can be in the same room as people using the official client, on the same
servers. It drives mpv and uses an egui interface rendered with wgpu (Metal on
macOS, Vulkan/DX12 on Linux/Windows).

## Why

The official client often does nothing when something can't be played, or
posts an easy-to-miss line in the chat log. This client always says why:

- **Untrusted domains.** If you double-click a URL whose domain isn't trusted,
  or someone else selects one, a dialog asks you to **Trust *domain* and
  play**, **Play just this once**, or **Don't play**. Trusting saves the domain
  to your config right away.
- **Playlist entries show their status.** An orange shield means the domain
  isn't trusted, and a red ⚠ means the client can't play the entry. Hover an
  entry to see why, for example: not in your media directories, no media
  directories set, a scheme other than http(s), or a malformed URL.
- **Load failures are explained.** If mpv can't open something, you get mpv's
  own error lines and a likely cause. For example: HTTP 404/403/401, yt-dlp not
  installed or outdated, unsupported site, DNS or TLS problems, a missing file.
- **Other refusals are explained too.** Messages appear when you're not
  connected, shared playlists are off (and whether you or the server turned
  them off), you're in a managed room without operator rights, you try to add a
  duplicate entry, the server renamed you because your name was taken, or a
  chat message was too long (it gets split into parts instead of cut off).
- **The connection's encryption is visible.** The status bar shows whether the
  connection uses TLS. If a server doesn't support TLS, a warning says so.

## Shared settings

The client reads and writes the official client's config file
(`~/.config/syncplay.ini` on Linux/macOS, `%APPDATA%\syncplay.ini` on Windows,
or `~/.syncplay` if it exists). Server, name, room, password, mpv path and
arguments, media directories, trusted domains and the sync thresholds all
carry over. When it saves, it changes only the keys involved and leaves the
rest of the file untouched. Set `SYNCPLAY_RS_CONFIG=/path/to/file.ini` to use
a different file.

## Installing from GitHub releases

On Linux (x86_64) and macOS, this installs the latest release:

```sh
curl -fsSL https://raw.githubusercontent.com/woolw/syncplay-rs/main/scripts/install.sh | sh
```

On Windows, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/woolw/syncplay-rs/main/scripts/install.ps1 | iex
```

Downloads are checked against the release's `SHA256SUMS`.

- **Linux:** installs `~/.local/bin/syncplay-rs` and a menu entry.
- **macOS:** installs `Syncplay-rs.app` in `~/Applications`, or replaces the
  one in `/Applications` if it's already there. It also links
  `~/.local/bin/syncplay-rs` to it.
- **Windows:** installs to `%LOCALAPPDATA%\Programs\syncplay-rs`, adds that
  folder to your user `PATH`, and adds a Start menu shortcut.

Options: `--version vX.Y.Z` / `-Version`, `--force` / `-Force` and
`--uninstall` / `-Uninstall`. To pass them, download the script first, or
see the comments at the top of each script. On NixOS, use the flake below.
The release binaries don't run there.

### Updating

syncplay-rs updates itself. At startup it asks GitHub whether there's a
newer release, and if there is, an **Update to X** button appears at the top
of the window. You can also press **Check for updates** there, or run
`syncplay-rs --update`. The download is checked against `SHA256SUMS` and
replaces the installed copy. On macOS the whole `Syncplay-rs.app` is
replaced, so its signature stays valid. The new version starts the next time
you open syncplay-rs.

To turn off the check at startup, set `checkForUpdatesAutomatically = False`
under `[general]` in syncplay.ini (the official client uses the same key).
Copies installed with Nix, and builds from source, don't replace
themselves. They tell you a new version is out and how to update instead.
Running the install script again also updates.

## Installing with Nix

The flake provides a package for `x86_64-linux`, `aarch64-linux` and
`aarch64-darwin`, and a module for NixOS, nix-darwin and home-manager. All
three modules expose `programs.syncplay-rs.enable` and
`programs.syncplay-rs.package`.

The package includes nixpkgs' mpv and yt-dlp as a fallback at the end of
`PATH`. Your own mpv, or an absolute `playerpath` in `syncplay.ini`, still
wins. If that absolute path no longer exists (a Nix store path after a
rebuild, say), the player is looked up by name on `PATH` instead. On macOS you also get `Syncplay-rs.app`, which nix-darwin and
home-manager put in your Applications folder. On Linux you get a desktop
entry.

Add the input:

```nix
inputs.syncplay-rs = {
  url = "github:woolw/syncplay-rs";
  inputs.nixpkgs.follows = "nixpkgs";
};
```

The simplest option is to install the package directly. This works the same
on NixOS and nix-darwin:

```nix
environment.systemPackages = [
  inputs.syncplay-rs.packages.${pkgs.stdenv.hostPlatform.system}.default
];
```

The package version comes from `Cargo.toml`, so it doesn't need to be set
anywhere else. Run `nix flake update syncplay-rs` to pull new commits.

Or use a module instead.

NixOS:

```nix
nixosConfigurations.host = nixpkgs.lib.nixosSystem {
  modules = [
    inputs.syncplay-rs.nixosModules.default
    { programs.syncplay-rs.enable = true; }
  ];
};
```

nix-darwin:

```nix
darwinConfigurations.mac = nix-darwin.lib.darwinSystem {
  modules = [
    inputs.syncplay-rs.darwinModules.default
    { programs.syncplay-rs.enable = true; }
  ];
};
```

home-manager:

```nix
imports = [ inputs.syncplay-rs.homeModules.default ];
programs.syncplay-rs.enable = true;
```

If you'd rather not use a module, there's `overlays.default`, which adds
`pkgs.syncplay-rs`. You can also install directly:
`nix profile install <url>` or `nix run <url>`.

To build without bundling mpv and yt-dlp, use
`syncplay-rs.override { withPlayer = false; }`.

## Building from source

You need mpv on your `PATH` (or set `playerpath` in the config). For site
links such as YouTube, you also need `yt-dlp`.

```sh
nix develop        # or: direnv allow
cargo run --release
nix build          # the same package the modules install, tests included
```

Without Nix, use any recent stable Rust toolchain. On Linux you also need the
usual winit/wgpu libraries (`libxkbcommon`, Wayland/X11, Vulkan or GL) and
GTK3 for the file picker.

## CI and releases (GitHub Actions)

- **`.github/workflows/ci.yml`** runs on every push and pull request. One
  job uses Nix: it does `nix build`, which also runs
  the tests, then fmt and clippy (`-D warnings`) inside `nix develop`. A
  second job cross-builds for Windows in a Debian container, and a third
  runs the tests on macOS.
- **`.github/workflows/release.yml`** builds
  `syncplay-rs-<tag>-x86_64-linux.tar.gz`,
  `syncplay-rs-<tag>-x86_64-windows.zip`,
  `syncplay-rs-<tag>-macos-universal.zip` and `SHA256SUMS`, then attaches
  them to the release. It runs in three cases:
  - You push a tag like `v0.2.0`, for example with `scripts/release.sh`.
    The release is created with a changelog built from the commits since the
    previous tag.
  - You publish a release with a new tag on GitHub. The binaries get attached,
    and notes you wrote yourself are kept.
  - You click **Run workflow** under Actions → release and enter an existing
    tag, for example to add binaries to an older release.

  The tag must match `version` in `Cargo.toml` at that tag. Nothing is
  published unless every platform built. Re-runs replace files with the same
  name. It uses the automatic job token, so you don't need a secret.
- **macOS by hand.** The workflow runs `scripts/build-macos.sh`, which works
  on any Mac too; `--upload` attaches the result with `gh`:

  ```sh
  git checkout v0.2.0
  scripts/build-macos.sh --upload
  ```

  Run this outside `nix develop`. It uses rustup and Apple's toolchain, so
  the app runs on any Mac, and it refuses to package a binary that links
  against `/nix/store`.

The release build uses a Debian 12 container, so the binaries don't depend on
`/nix/store`. `.github/scripts/setup-linux.sh` installs the build
dependencies with `apt`, or with `dnf` on Fedora.

To cut a release, use the script. It keeps `Cargo.toml`, `Cargo.lock`, the
flake and the tag at the same version, and runs the tests before tagging.
Run it from a normal shell; it enters `nix develop` itself where needed:

```sh
scripts/release.sh 0.2.0              # bump, test, commit, tag, push
scripts/release.sh 0.2.0 --no-push    # stop after the local commit and tag
```

`Cargo.toml` is the only place the version is written. The flake reads it,
`syncplay-rs --version` and the macOS `Info.plist` use it, and the release
workflow rejects a tag that doesn't match it.

## Command line

The command line matches the official client's common form, so tools like
ani-cli can launch it:

```sh
syncplay-rs [options] [file-or-url] [-- mpv-args...]
syncplay-rs -a syncplay.pl:8999 -n me -r movienight https://example.com/ep1.mp4 -- --force-media-title="Ep 1"
```

`-a/--host`, `-n/--name`, `-r/--room`, `-p/--password` and `--player-path`
override `syncplay.ini` for that run only. A file or URL is opened once
you're connected. It's also added to the room's shared playlist if it isn't
already there, so others in the room can play it without whatever tool
launched it.

### Shared subtitles, referrer and title

Some mpv arguments after `--` belong to that one file: `--sub-file=<url>`,
`--referrer=`, `--user-agent=` and `--force-media-title=`. syncplay-rs
applies them only to that file and shares them with other syncplay-rs users
in the room. A friend who double-clicks the entry, or joins later, gets the
same subtitles and referrer. A stream that answers 403 without the referrer
plays for them too. Entries with shared options show `[CC]` in the
playlist, and hovering shows the details.

- **Official clients** in the room still see a normal URL and play it as
  before, without the extras.
- **Encrypted:** the options are encrypted with a key derived from the room
  name, because servers that don't isolate rooms broadcast this information
  to every user.
- **Not shared:** local subtitle files never leave your machine. Nothing is
  shared when `filenamePrivacyMode` hides or hashes filenames, because the
  options would reveal the link.
- **Size limit:** only the current and next entries are shared, which keeps
  every message well under the 16 KiB line limit of official clients.

Like the official client, syncplay-rs exits when you close mpv. If mpv
crashes, the app stays open with a **Restart mpv** button.

## Using it

- **Double-click** a playlist entry to play it. Double-click a user's file to
  open the same thing. Double-click a user in another room to join it.
- **Right-click** a playlist entry to play, trust its domain, copy, reorder or
  remove it.
- **Add** entries by pasting a URL or path, with **Add files…**, or by
  dropping files onto the window.
- The **Settings** tab, next to **Chat**, holds the chat options, the update
  check, and the trusted domains and media directories lists. Chat and update
  options apply and save as soon as you change them; the lists have their own
  **Save** buttons. Trusted domain entries can be `site.com`, `*.site.com`
  (a `*` matches one subdomain level) or `site.com/path`.
- **Readiness** and **autoplay** work like in the official client. Managed
  rooms (`+room:PASSWORD`) are supported.
- **Chat inside mpv**, like the official client. Press **Enter** in the
  mpv window to type a message, **Enter** again to send it and **Esc** to
  cancel. Messages show in one of two styles, set in **Settings** (or
  `chatOutputMode` in syncplay.ini): **Chatroom** lists them at the bottom
  left of the video, fading out after 15 seconds; **Scrolling** slides each one
  across the top of the video. While you're typing, recent ones are listed
  above the prompt. Typing needs mpv 0.38 or newer. Typing and the chat
  display can each be turned off in **Settings** (`chatInputEnabled` and
  `chatOutputEnabled`); with the display off, messages appear as plain OSD
  text. All chat settings apply to a running mpv straight away. To use
  another key, put
  `KEY script-binding syncplay_rs_chat/chat` in mpv's `input.conf`.

## Debugging

- `SYNCPLAY_RS_DEBUG=1` prints all mpv IPC traffic to stderr.
- `SYNCPLAY_RS_SCREENSHOT=out.ppm` saves one rendered frame after a few
  seconds (`SYNCPLAY_RS_SCREENSHOT_DELAY` changes the wait).

## Tests

```sh
cargo test
# End-to-end against a real server (e.g. the official `syncplayServer --port 18999`),
# using headless mpv. Needs a folder containing a playable test.mp4:
SYNCPLAY_TEST_SERVER=127.0.0.1:18999 SYNCPLAY_TEST_MEDIA=/dir/with/test.mp4 \
  cargo test live -- --ignored --nocapture
# STARTTLS handshake only (no login):
SYNCPLAY_TLS_TEST=syncplay.pl:8999 cargo test tls_handshake -- --ignored
# Reads the latest GitHub release and matches this platform's asset (network):
cargo test live_update_check -- --ignored
# In-player chat round trip through mpv (needs mpv 0.38+ on PATH):
cargo test live_chat -- --ignored
```

## Layout

| File | What it does |
|---|---|
| `src/client.rs` | Protocol handling, playback sync, readiness and the shared playlist, ported from the official `client.py`/`protocols.py` |
| `src/trust.rs` | Trusted-domain matching that returns a reason instead of a bool |
| `src/mpv.rs` | mpv over JSON IPC (Unix socket / Windows named pipe), plus load-failure diagnosis |
| `src/syncplay_rs_chat.lua` | mpv script for the in-player chat (prompt and on-screen messages), built into the binary |
| `src/net.rs` | TCP + STARTTLS (rustls), newline-delimited JSON, reconnect with backoff |
| `src/config.rs` | `syncplay.ini` reading and minimal in-place writing |
| `src/media_opts.rs` | Per-file options (subtitles, referrer, ...) shared encrypted between syncplay-rs clients |
| `src/cli.rs` | Command line (official-client-compatible `[file] -- [mpv args]`) |
| `src/update.rs` | Self-update from GitHub releases (`self_update`), used by the update button and `--update` |
| `scripts/build-macos.sh` | Universal, ad-hoc signed macOS app; `--upload` attaches it to the release |
| `scripts/release.sh` | Version-synced release: bump, check, commit, tag, push |
| `scripts/install.sh`, `scripts/install.ps1` | Install or update from the latest GitHub release |
| `src/media.rs` | Media-directory file index |
| `src/app.rs`, `src/view.rs` | egui UI, and the state/commands shared with the core |

## License

syncplay-rs is licensed under the [EUPL 1.2](LICENSE). Parts of it are
ported from the official [Syncplay](https://github.com/Syncplay/syncplay)
client, which is Apache-2.0 licensed. [NOTICE](NOTICE) says which parts.
