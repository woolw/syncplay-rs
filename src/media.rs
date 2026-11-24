//! Finds playlist filenames inside the configured media search directories.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::sync::Notify;

#[derive(Clone, Default)]
pub struct MediaIndex {
    inner: Arc<RwLock<Index>>,
    rescan: Arc<Notify>,
}

#[derive(Default)]
struct Index {
    dirs: Vec<String>,
    files: HashMap<String, PathBuf>,
    scanned: bool,
}

impl MediaIndex {
    pub fn new(dirs: Vec<String>) -> Self {
        let idx = MediaIndex::default();
        idx.inner.write().unwrap().dirs = dirs;
        idx
    }

    pub fn dirs(&self) -> Vec<String> {
        self.inner.read().unwrap().dirs.clone()
    }

    /// Replaces the search directories and rescans right away.
    pub fn set_dirs(&self, dirs: Vec<String>) {
        {
            let mut i = self.inner.write().unwrap();
            i.dirs = dirs;
            i.files.clear();
            i.scanned = false;
        }
        self.rescan.notify_one();
    }

    pub fn find(&self, filename: &str) -> Option<PathBuf> {
        self.inner.read().unwrap().files.get(filename).cloned()
    }

    pub fn has_scanned(&self) -> bool {
        self.inner.read().unwrap().scanned
    }

    /// Re-scans in the background every 30s (like Syncplay's folder cache).
    pub fn spawn_refresher(&self) {
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                let dirs = me.dirs();
                let scan_dirs = dirs.clone();
                let files = tokio::task::spawn_blocking(move || scan(&scan_dirs))
                    .await
                    .unwrap_or_default();
                {
                    let mut i = me.inner.write().unwrap();
                    // Drop the result if the directories changed mid-scan;
                    // set_dirs has already queued another pass.
                    if i.dirs == dirs {
                        i.files = files;
                        i.scanned = true;
                    }
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                    _ = me.rescan.notified() => {}
                }
            }
        });
    }
}

fn scan(dirs: &[String]) -> HashMap<String, PathBuf> {
    let mut files = HashMap::new();
    for dir in dirs {
        for entry in walkdir::WalkDir::new(Path::new(dir))
            .follow_links(true)
            .into_iter()
            .flatten()
        {
            if entry.file_type().is_file()
                && let Some(name) = entry.file_name().to_str()
            {
                files
                    .entry(name.to_string())
                    .or_insert_with(|| entry.path().to_path_buf());
            }
        }
    }
    files
}
