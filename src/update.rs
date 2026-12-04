//! Updating syncplay-rs in place from its GitHub releases (via `self_update`).
//!
//! Downloads are checked against the release's `SHA256SUMS` and GitHub's own
//! per-asset digest. On macOS the whole `Syncplay-rs.app` is swapped, so its
//! signature stays valid; elsewhere the running executable is replaced (on
//! Windows by renaming it aside first). The new version starts with the next
//! launch.
//!
//! Everything here blocks: call it from `spawn_blocking` or a plain thread.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use self_update::backends::github;

const OWNER: &str = "woolw";
const REPO: &str = "syncplay-rs";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// How the release assets for this platform are laid out.
enum Layout {
    /// The executable at this path inside the archive.
    Binary(&'static str),
    /// A macOS app bundle at this path inside the archive.
    Bundle(&'static str),
}

/// The asset-name fragment for this platform, and what's in that asset.
fn platform() -> Option<(&'static str, Layout)> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some((
            "x86_64-linux",
            Layout::Binary("syncplay-rs-v{{ version }}-x86_64-linux/syncplay-rs"),
        ))
    } else if cfg!(all(windows, target_arch = "x86_64")) {
        Some((
            "x86_64-windows",
            Layout::Binary("syncplay-rs-v{{ version }}-x86_64-windows/syncplay-rs.exe"),
        ))
    } else if cfg!(target_os = "macos") {
        Some(("macos-universal", Layout::Bundle("Syncplay-rs.app")))
    } else {
        None
    }
}

/// Why this copy can't replace itself (and how to update it instead), if
/// it can't. Checked before offering an update, so nothing is downloaded
/// for an install that something else manages.
pub fn cannot_self_update() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let exe = exe.canonicalize().unwrap_or(exe);
    why_not_self_updatable(&exe, platform().is_some())
}

fn why_not_self_updatable(exe: &Path, has_release_build: bool) -> Option<String> {
    if exe.starts_with("/nix/store") {
        return Some(
            "this copy was installed with Nix; update it with `nix flake update syncplay-rs` and a rebuild".into(),
        );
    }
    if !has_release_build {
        return Some(
            "there are no release builds for this platform; update with Nix or build from source"
                .into(),
        );
    }
    // target/<profile>/exe or target/<triple>/<profile>/exe. Cargo marks
    // every target dir (also a custom CARGO_TARGET_DIR) with CACHEDIR.TAG.
    let in_cargo_target = exe.ancestors().skip(2).take(2).any(|dir| {
        dir.file_name().is_some_and(|n| n == "target") || dir.join("CACHEDIR.TAG").is_file()
    });
    if in_cargo_target {
        return Some("this is a development build; update it with `git pull` and a rebuild".into());
    }
    if cfg!(target_os = "macos") && app_bundle(exe).is_none() {
        return Some(
            "only the Syncplay-rs.app from the releases can update itself; install that instead"
                .into(),
        );
    }
    None
}

/// The `.app` a macOS executable runs from.
fn app_bundle(exe: &Path) -> Option<PathBuf> {
    exe.ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))
        .map(Path::to_path_buf)
}

fn configure(target: &str, layout: &Layout) -> github::UpdateBuilder {
    let mut b = github::Update::configure();
    b.repo_owner(OWNER)
        .repo_name(REPO)
        .bin_name("syncplay-rs")
        .target(target)
        .current_version(CURRENT)
        .checksum_from_asset("SHA256SUMS")
        .timeout(std::time::Duration::from_secs(60))
        .unattended()
        .show_download_progress(false);
    match layout {
        Layout::Binary(path) => {
            b.bin_path_in_archive(*path);
        }
        Layout::Bundle(path) => {
            b.bundle_path_in_archive(*path);
        }
    }
    b
}

/// The newest release's version if it's newer than this one, `None` if
/// this is current.
pub fn check() -> Result<Option<String>> {
    let (target, layout) =
        platform().ok_or_else(|| anyhow!("no release builds for this platform"))?;
    let newer = configure(target, &layout)
        .build()
        .context("setting up the update check")?
        .is_update_available()
        .context("asking GitHub for the latest release")?;
    Ok(newer.map(|r| r.version().to_string()))
}

/// Installs release `version` over this copy. Returns the version now
/// installed; it starts with the next launch.
pub fn install(version: &str) -> Result<String> {
    if let Some(why) = cannot_self_update() {
        return Err(anyhow!("can't update in place: {why}"));
    }
    let (target, layout) =
        platform().ok_or_else(|| anyhow!("no release builds for this platform"))?;
    let status = configure(target, &layout)
        // Pinned: left alone, self_update prefers a semver-compatible
        // release, which for 0.x means it wouldn't cross to a new minor.
        .release_tag(format!("v{version}"))
        .build()
        .context("setting up the update")?
        .update()
        .with_context(|| format!("installing syncplay-rs {version}"))?;
    note_version_for_installer(status.version());
    Ok(status.version().to_string())
}

/// `scripts/install.ps1` remembers the installed version in `version.txt`
/// (the Windows exe prints nothing for `--version`); keep it in step.
fn note_version_for_installer(version: &str) {
    if let Some(file) = std::env::current_exe()
        .ok()
        .and_then(|e| Some(e.parent()?.join("version.txt")))
        .filter(|f| f.is_file())
    {
        let _ = std::fs::write(file, format!("{version}\n"));
    }
}

/// `syncplay-rs --update`: check and install from the command line.
pub fn run_cli() -> i32 {
    println!("syncplay-rs {CURRENT}: checking for updates…");
    let newest = match check() {
        Ok(Some(v)) => v,
        Ok(None) => {
            println!("You have the latest version.");
            return 0;
        }
        Err(e) => {
            eprintln!("error: {e:#}");
            return 1;
        }
    };
    if let Some(why) = cannot_self_update() {
        println!("syncplay-rs {newest} is out, but {why}.");
        return 1;
    }
    println!("Installing syncplay-rs {newest}…");
    match install(&newest) {
        Ok(v) => {
            println!("Updated to {v}. It starts the next time you open syncplay-rs.");
            0
        }
        Err(e) => {
            eprintln!("error: {e:#}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_installs_dont_update_themselves() {
        let nix = Path::new("/nix/store/abc-syncplay-rs-0.3.3/bin/.syncplay-rs-wrapped");
        assert!(why_not_self_updatable(nix, true).unwrap().contains("Nix"));
        let dev = Path::new("/home/me/syncplay-rs/target/release/syncplay-rs");
        assert!(
            why_not_self_updatable(dev, true)
                .unwrap()
                .contains("development")
        );
        let local = Path::new("/home/me/.local/bin/syncplay-rs");
        assert!(
            why_not_self_updatable(local, false)
                .unwrap()
                .contains("platform")
        );
        if !cfg!(target_os = "macos") {
            assert_eq!(why_not_self_updatable(local, true), None);
        }
    }

    #[test]
    fn finds_the_app_bundle() {
        let exe = Path::new("/Applications/Syncplay-rs.app/Contents/MacOS/syncplay-rs");
        assert_eq!(
            app_bundle(exe).as_deref(),
            Some(Path::new("/Applications/Syncplay-rs.app"))
        );
        assert_eq!(app_bundle(Path::new("/usr/local/bin/syncplay-rs")), None);
    }

    /// Needs network: `cargo test live_update_check -- --ignored`.
    #[test]
    #[ignore]
    fn live_update_check() {
        // Whatever the answer, the release list must be readable and match
        // this platform's assets.
        let newer = check().unwrap();
        println!("newer release: {newer:?}");
    }
}
