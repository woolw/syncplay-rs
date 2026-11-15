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
  url = "git+https://git.woolw.dev/woolw/syncplay-rs.git";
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

## CI and releases (Forgejo Actions)

- **`.forgejo/workflows/ci.yml`** runs on every push and pull request. One
  job runs in a `nixos/nix` container: it does `nix build`, which also runs
  the tests, then fmt and clippy (`-D warnings`) inside `nix develop`. A
  second job cross-builds for Windows in a Debian container.
- **`.forgejo/workflows/release.yml`** builds
  `syncplay-rs-<tag>-x86_64-linux.tar.gz`,
  `syncplay-rs-<tag>-x86_64-windows.zip` and `SHA256SUMS`, then attaches
  them to the release. It runs in three cases:
  - You push a tag like `v0.2.0`, for example with `scripts/release.sh`.
    The release is created with a changelog built from the commits since the
    previous tag.
  - You publish a release in the Forgejo web UI. The binaries get attached,
    and notes you wrote yourself are kept.
  - You click **Run workflow** under Actions → release and enter an existing
    tag, for example to add binaries to an older release.

  The tag must match `version` in `Cargo.toml` at that tag. If a release
  already has its binaries, the run stops early, so overlapping triggers
  don't build twice. Re-runs replace files with the same name. It uses the
  automatic job token, so you don't need a secret.
- **macOS.** Linux runners can't build it, because linking needs Apple's
  SDK. Either build it by hand on a Mac and attach it to the release:

  ```sh
  git checkout v0.2.0
  FORGEJO_TOKEN=<token with write:repository> scripts/build-macos.sh --upload
  ```

  Run this outside `nix develop`. It uses rustup and Apple's toolchain, so
  the app runs on any Mac, and it refuses to package a binary that links
  against `/nix/store`. Without `--upload` it only builds
  `dist/macos/syncplay-rs-<tag>-macos-universal.zip`, a universal,
  ad-hoc-signed app.

  Or automate it: register a `forgejo-runner` on a Mac in host mode with
  the label `macos`, and set the repository variable `MACOS_RELEASE=true`.
  The release workflow then runs the same script for every release.

All Linux jobs use `runs-on: docker`. The Nix job bootstraps Node.js into
`nixos/nix:latest` for `actions/checkout`, like the dotfiles checks do. The
release build uses `node:20-bookworm`, so the binaries don't depend on
`/nix/store`. `.forgejo/scripts/setup-linux.sh` installs the build
dependencies with `apt`, or with `dnf` on Fedora.

To cut a release, use the script. It keeps `Cargo.toml`, `Cargo.lock`, the
flake and the tag at the same version, and runs the tests before tagging:

```sh
nix develop -c scripts/release.sh 0.2.0 --push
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
- **Trusted domains…** edits the list. Entries can be `site.com`,
  `*.site.com` (a `*` matches one subdomain level) or `site.com/path`.
- **Readiness** and **autoplay** work like in the official client. Managed
  rooms (`+room:PASSWORD`) are supported.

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
```

## Layout

| File | What it does |
|---|---|
| `src/client.rs` | Protocol handling, playback sync, readiness and the shared playlist, ported from the official `client.py`/`protocols.py` |
| `src/trust.rs` | Trusted-domain matching that returns a reason instead of a bool |
| `src/mpv.rs` | mpv over JSON IPC (Unix socket / Windows named pipe), plus load-failure diagnosis |
| `src/net.rs` | TCP + STARTTLS (rustls), newline-delimited JSON, reconnect with backoff |
| `src/config.rs` | `syncplay.ini` reading and minimal in-place writing |
| `src/media_opts.rs` | Per-file options (subtitles, referrer, ...) shared encrypted between syncplay-rs clients |
| `src/cli.rs` | Command line (official-client-compatible `[file] -- [mpv args]`) |
| `scripts/build-macos.sh` | Universal, ad-hoc signed macOS app; `--upload` attaches it to the release |
| `scripts/release.sh` | Version-synced release: bump, check, commit, tag, push |
| `src/media.rs` | Media-directory file index |
| `src/app.rs`, `src/view.rs` | egui UI, and the state/commands shared with the core |
