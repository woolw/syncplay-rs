//! URL trust checks, ported from `SyncplayClient._isURITrustableAndTrusted`,
//! but returning *why* a URL isn't trusted instead of a bare bool.

use url::Url;

pub fn is_url(s: &str) -> bool {
    s.contains("://")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrlTrust {
    /// Matches a trusted-domain entry (or trust checks are switched off).
    Trusted,
    /// http(s) URL whose host isn't in the trusted-domain list. `domain` is
    /// what would get added (host without a leading `www.`).
    Untrusted { domain: String },
    /// Host matches an entry, but the entry restricts the path (`host/path`).
    PathNotTrusted {
        domain: String,
        entries: Vec<String>,
    },
    /// Not http/https; Syncplay never auto-switches to these.
    UnsupportedScheme { scheme: String },
    /// Couldn't be parsed or has no host.
    Malformed { reason: String },
}

impl UrlTrust {
    pub fn is_trusted(&self) -> bool {
        matches!(self, UrlTrust::Trusted)
    }

    /// The domain the user could add to make this URL trusted, if any.
    pub fn addable_domain(&self) -> Option<&str> {
        match self {
            UrlTrust::Untrusted { domain } | UrlTrust::PathNotTrusted { domain, .. } => {
                Some(domain)
            }
            _ => None,
        }
    }

    pub fn explain(&self) -> String {
        match self {
            UrlTrust::Trusted => "trusted".into(),
            UrlTrust::Untrusted { domain } => format!("'{domain}' is not in your trusted domains"),
            UrlTrust::PathNotTrusted { domain, entries } => format!(
                "'{domain}' is only trusted for specific paths ({}), and this URL is outside them",
                entries.join(", ")
            ),
            UrlTrust::UnsupportedScheme { scheme } => {
                format!("'{scheme}://' links are never trusted, only http:// and https://")
            }
            UrlTrust::Malformed { reason } => format!("the URL could not be parsed ({reason})"),
        }
    }
}

fn wildcard_match(pattern: &str, host: &str) -> bool {
    // Like the official `re.escape(d).replace("\\*", "([^.]+)")`: each '*'
    // matches one or more characters within a single DNS label.
    fn glob(p: &[u8], s: &[u8]) -> bool {
        match p.split_first() {
            None => s.is_empty(),
            Some((b'*', rest)) => (1..=s.len())
                .take_while(|&i| s[i - 1] != b'.')
                .any(|i| glob(rest, &s[i..])),
            Some((c, rest)) => s.first() == Some(c) && glob(rest, &s[1..]),
        }
    }
    glob(
        pattern.to_lowercase().as_bytes(),
        host.to_lowercase().as_bytes(),
    )
}

pub fn check(url: &str, trusted_domains: &[String], only_trusted: bool) -> UrlTrust {
    let parsed = match Url::parse(url) {
        Ok(u) => u,
        Err(e) => {
            return UrlTrust::Malformed {
                reason: e.to_string(),
            };
        }
    };
    let scheme = parsed.scheme().to_string();
    if scheme != "http" && scheme != "https" {
        return UrlTrust::UnsupportedScheme { scheme };
    }
    let Some(host) = parsed.host_str().map(str::to_lowercase) else {
        return UrlTrust::Malformed {
            reason: "no host".into(),
        };
    };
    if !only_trusted {
        return UrlTrust::Trusted;
    }
    let mut path_entries = Vec::new();
    for entry in trusted_domains {
        let (domain, path) = entry.split_once('/').unwrap_or((entry, ""));
        let domain = domain.to_lowercase();
        let host_match = host == domain
            || host == format!("www.{domain}")
            || (domain.contains('*') && wildcard_match(&domain, &host));
        if !host_match {
            continue;
        }
        if !path.is_empty() && !parsed.path().starts_with(&format!("/{path}")) {
            path_entries.push(entry.clone());
            continue;
        }
        return UrlTrust::Trusted;
    }
    let domain = host
        .strip_prefix("www.")
        .map(str::to_string)
        .unwrap_or(host);
    if path_entries.is_empty() {
        UrlTrust::Untrusted { domain }
    } else {
        UrlTrust::PathNotTrusted {
            domain,
            entries: path_entries,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doms(d: &[&str]) -> Vec<String> {
        d.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn basic() {
        let t = doms(&["youtube.com", "*.wixstatic.com", "example.org/videos"]);
        assert!(check("https://www.youtube.com/watch?v=x", &t, true).is_trusted());
        assert!(check("https://youtube.com/x", &t, true).is_trusted());
        assert!(check("https://video.wixstatic.com/a.mp4", &t, true).is_trusted());
        assert!(!check("https://a.b.wixstatic.com/a.mp4", &t, true).is_trusted());
        assert!(check("https://example.org/videos/1.mp4", &t, true).is_trusted());
        assert_eq!(
            check("https://example.org/other.mp4", &t, true),
            UrlTrust::PathNotTrusted {
                domain: "example.org".into(),
                entries: doms(&["example.org/videos"])
            }
        );
        assert_eq!(
            check("https://www.vimeo.com/1", &t, true),
            UrlTrust::Untrusted {
                domain: "vimeo.com".into()
            }
        );
        assert!(matches!(
            check("rtmp://x.com/a", &t, true),
            UrlTrust::UnsupportedScheme { .. }
        ));
        assert!(check("https://anything.net/", &t, false).is_trusted());
        assert!(!check("ftp://anything.net/", &t, false).is_trusted());
    }

    #[test]
    fn wildcards() {
        assert!(wildcard_match("*.x.com", "cdn.x.com"));
        assert!(wildcard_match("cdn*.x.com", "cdn4.x.com"));
        assert!(!wildcard_match("*.x.com", "x.com"));
        assert!(!wildcard_match("*.x.com", "a.b.x.com"));
    }
}
