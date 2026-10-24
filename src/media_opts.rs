//! Per-entry playback options (subtitles, referrer, user agent, title) that
//! syncplay-rs clients share with each other, so a link opened by e.g.
//! ani-cli also plays with subtitles for friends who just double-click it.
//!
//! They travel in our Syncplay `features` (official clients ignore unknown
//! keys), encrypted with a key derived from the room name: servers that
//! don't isolate rooms send everyone's features to every user, and the
//! links shouldn't leak outside the room.

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use serde::{Deserialize, Serialize};

use crate::trust::is_url;

/// Key in our features object.
pub const FEATURE_KEY: &str = "syncplayRsMedia";
/// Encoded payload budget per client. Official clients (Twisted) drop the
/// connection on lines over 16 KiB, and a user list carries every user's
/// features, so this stays well below that even with a few of us in a room.
const MAX_ENCODED_LEN: usize = 3000;
const MAX_SUBS: usize = 4;
const MAX_URL_LEN: usize = 2048;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MediaOpts {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub referrer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "ua")]
    pub user_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

fn http_url(s: &str) -> bool {
    (s.starts_with("http://") || s.starts_with("https://")) && s.len() <= MAX_URL_LEN
}

fn clean_text(s: &str, max: usize) -> Option<String> {
    let t: String = s.chars().filter(|c| !c.is_control()).take(max).collect();
    let t = t.trim().to_string();
    (!t.is_empty()).then_some(t)
}

impl MediaOpts {
    pub fn is_empty(&self) -> bool {
        self.subs.is_empty()
            && self.referrer.is_none()
            && self.user_agent.is_none()
            && self.title.is_none()
    }

    /// Only what's safe and useful to hand to someone else's mpv: http(s)
    /// URLs (no local files), bounded sizes, no control characters.
    pub fn shareable(&self) -> MediaOpts {
        MediaOpts {
            subs: self
                .subs
                .iter()
                .filter(|s| http_url(s))
                .take(MAX_SUBS)
                .cloned()
                .collect(),
            referrer: self.referrer.clone().filter(|r| http_url(r)),
            user_agent: self.user_agent.as_deref().and_then(|u| clean_text(u, 300)),
            title: self.title.as_deref().and_then(|t| clean_text(t, 200)),
        }
    }

    /// Short description for the UI.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if !self.subs.is_empty() {
            parts.push(format!("{} subtitle track(s)", self.subs.len()));
        }
        if self.referrer.is_some() {
            parts.push("referrer".to_string());
        }
        if self.user_agent.is_some() {
            parts.push("user agent".to_string());
        }
        if let Some(t) = &self.title {
            parts.push(format!("title \"{t}\""));
        }
        parts.join(", ")
    }

    /// Splits mpv arguments into per-file options we understand (and can
    /// share) and everything else. Returns (options, other args, warnings).
    pub fn extract_from_args(args: &[String]) -> (MediaOpts, Vec<String>, Vec<String>) {
        let mut opts = MediaOpts::default();
        let mut rest = Vec::new();
        let mut warnings = Vec::new();
        for arg in args {
            let Some((key, value)) = arg.trim_start_matches('-').split_once('=') else {
                rest.push(arg.clone());
                continue;
            };
            if !arg.starts_with("--") {
                rest.push(arg.clone());
                continue;
            }
            match key {
                "sub-file" | "sub-files-append" | "sub-files-add" => {
                    if !is_url(value) {
                        warnings.push(format!(
                            "Subtitle '{value}' is a local file, so only you will see it. Pass its URL to share it with the room."
                        ));
                    }
                    opts.subs.push(value.to_string());
                }
                "referrer" => opts.referrer = Some(value.to_string()),
                "user-agent" => opts.user_agent = Some(value.to_string()),
                "force-media-title" => opts.title = Some(value.to_string()),
                _ => rest.push(arg.clone()),
            }
        }
        (opts, rest, warnings)
    }
}

fn room_key(room: &str) -> LessSafeKey {
    let digest = ring::digest::digest(
        &ring::digest::SHA256,
        format!("syncplay-rs media v1\0{room}").as_bytes(),
    );
    LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, digest.as_ref()).expect("32-byte key"))
}

/// Encodes entries (in priority order) for `room`, dropping lower-priority
/// entries until the payload fits the size budget.
pub fn encode(room: &str, entries: &[(String, MediaOpts)]) -> Option<String> {
    let mut take = entries.len();
    while take > 0 {
        let map: BTreeMap<&str, MediaOpts> = entries[..take]
            .iter()
            .map(|(k, v)| (k.as_str(), v.shareable()))
            .filter(|(_, v)| !v.is_empty())
            .collect();
        if map.is_empty() {
            return None;
        }
        let mut plain = serde_json::to_vec(&map).ok()?;
        let nonce_bytes: [u8; 12] = rand::random();
        room_key(room)
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce_bytes),
                Aad::empty(),
                &mut plain,
            )
            .ok()?;
        let mut blob = nonce_bytes.to_vec();
        blob.extend_from_slice(&plain);
        let encoded = URL_SAFE_NO_PAD.encode(blob);
        if encoded.len() <= MAX_ENCODED_LEN {
            return Some(encoded);
        }
        take -= 1;
    }
    None
}

/// Decodes a payload advertised by someone in `room`. Anything malformed,
/// from another room, or tampered with yields `None`.
pub fn decode(room: &str, payload: &str) -> Option<BTreeMap<String, MediaOpts>> {
    if payload.len() > MAX_ENCODED_LEN * 2 {
        return None;
    }
    let blob = URL_SAFE_NO_PAD.decode(payload).ok()?;
    if blob.len() < 12 + CHACHA20_POLY1305.tag_len() {
        return None;
    }
    let (nonce, rest) = blob.split_at(12);
    let mut buf = rest.to_vec();
    let plain = room_key(room)
        .open_in_place(
            Nonce::try_assume_unique_for_key(nonce).ok()?,
            Aad::empty(),
            &mut buf,
        )
        .ok()?;
    let map: BTreeMap<String, MediaOpts> = serde_json::from_slice(plain).ok()?;
    Some(
        map.into_iter()
            .map(|(k, v)| (k, v.shareable()))
            .filter(|(_, v)| !v.is_empty())
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_ani_cli_args() {
        let args: Vec<String> = [
            "--sub-file=https://cdn.example/sub.vtt",
            "--referrer=https://example.net/",
            "--force-media-title=Show Episode 3",
            "--script-opts=skip-op_start=1",
            "--sub-file=/tmp/local.vtt",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let (opts, rest, warnings) = MediaOpts::extract_from_args(&args);
        assert_eq!(
            opts.subs,
            vec!["https://cdn.example/sub.vtt", "/tmp/local.vtt"]
        );
        assert_eq!(opts.referrer.as_deref(), Some("https://example.net/"));
        assert_eq!(opts.title.as_deref(), Some("Show Episode 3"));
        assert_eq!(rest, vec!["--script-opts=skip-op_start=1"]);
        assert_eq!(warnings.len(), 1);
        // The local subtitle is kept for yourself but never shared.
        assert_eq!(opts.shareable().subs, vec!["https://cdn.example/sub.vtt"]);
    }

    #[test]
    fn roundtrip_is_room_bound_and_tamper_proof() {
        let opts = MediaOpts {
            subs: vec!["https://s/x.vtt".into()],
            title: Some("T".into()),
            ..Default::default()
        };
        let enc = encode("movienight", &[("https://v/ep1.m3u8".into(), opts.clone())]).unwrap();
        let dec = decode("movienight", &enc).unwrap();
        assert_eq!(dec.get("https://v/ep1.m3u8"), Some(&opts));
        assert!(decode("otherroom", &enc).is_none());
        let mut bad = enc.into_bytes();
        let last = bad.len() - 1;
        bad[last] = if bad[last] == b'A' { b'B' } else { b'A' };
        assert!(decode("movienight", std::str::from_utf8(&bad).unwrap()).is_none());
    }

    #[test]
    fn budget_drops_low_priority_entries() {
        let long = |i: usize| MediaOpts {
            subs: vec![format!("https://s/{}{}.vtt", "x".repeat(900), i)],
            ..Default::default()
        };
        let entries: Vec<(String, MediaOpts)> = (0..6)
            .map(|i| (format!("https://v/{i}"), long(i)))
            .collect();
        let enc = encode("r", &entries).unwrap();
        assert!(enc.len() <= MAX_ENCODED_LEN);
        let dec = decode("r", &enc).unwrap();
        assert!(
            dec.contains_key("https://v/0"),
            "highest priority entry must survive"
        );
        assert!(dec.len() < 6);
    }

    #[test]
    fn shareable_strips_unsafe_values() {
        let o = MediaOpts {
            subs: vec!["file:///etc/passwd".into(), "/tmp/a.vtt".into()],
            referrer: Some("javascript:x".into()),
            user_agent: Some("UA\nInjected: 1".into()),
            title: Some("  ".into()),
        };
        let s = o.shareable();
        assert!(s.subs.is_empty() && s.referrer.is_none() && s.title.is_none());
        assert_eq!(s.user_agent.as_deref(), Some("UAInjected: 1"));
    }
}
