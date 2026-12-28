//! Safe link and open-target validation for `open "..."`.
//!
//! Only `https://`, `http://`, and restricted `mailto:` (subject & body only) links are allowed.
//! Dangerous schemes (`file:`, `javascript:`, `data:`, `ms-msdt:`, `cmd:`, `shell:`, etc.) are rejected.

use url::Url;

const COMMON_TLDS: &[&str] = &[
    "com", "org", "net", "io", "dev", "ai", "run", "app", "co", "edu", "gov", "cn", "uk", "de",
    "fr", "jp", "kr", "ca", "au", "in", "br", "ru", "es", "it", "nl", "se", "ch", "me", "tv",
    "gg", "xyz", "info", "biz", "tech", "cloud", "site", "online", "store", "wiki", "so", "sh",
    "to", "cc", "ly", "fm", "im", "pro", "page", "link", "tools",
];

/// Validate a link passed to `open`. Returns `None` if valid (or if it is a plain app/folder name
/// without a scheme), or `Some(reason)` if it uses a forbidden/malformed scheme.
pub fn link_error(target: &str) -> Option<String> {
    let t = target.trim();
    if t.is_empty() {
        return Some("empty open target".into());
    }
    if t.chars().any(|c| c.is_control()) {
        return Some("control character in open target".into());
    }
    let lower = t.to_ascii_lowercase();
    if let Some(colon) = lower.find(':') {
        let scheme = &lower[..colon];
        // Allow bare Windows drive paths only if explicitly rejected? Freefall blocks arbitrary file paths;
        // open supports app/folder names or safe URLs.
        let looks_like_scheme = !scheme.is_empty()
            && scheme.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        if looks_like_scheme {
            match scheme {
                "http" | "https" => {
                    let parsed = Url::parse(t).map_err(|_| "invalid http(s) URL".to_string());
                    match parsed {
                        Ok(u) if u.host_str().is_some() => return None,
                        Ok(_) => return Some("URL missing host".into()),
                        Err(e) => return Some(e),
                    }
                }
                "mailto" => {
                    let parsed = match Url::parse(t) {
                        Ok(u) => u,
                        Err(_) => return Some("invalid mailto URL".into()),
                    };
                    // Restrict mailto query parameters strictly to `subject` and `body`.
                    for (k, _) in parsed.query_pairs() {
                        let kl = k.to_ascii_lowercase();
                        if kl != "subject" && kl != "body" {
                            return Some(format!("unsupported mailto parameter '{k}'"));
                        }
                    }
                    let addr = parsed.path();
                    if !addr.contains('@') || addr.starts_with('@') || addr.ends_with('@') {
                        return Some("invalid mailto address".into());
                    }
                    return None;
                }
                other => {
                    return Some(format!("forbidden URL scheme '{other}:'"));
                }
            }
        }
    }
    None
}

/// Convert a bare domain (like `github.com/trending`) or valid link into a canonical URL if applicable.
pub fn instant_link(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t.chars().any(char::is_whitespace) {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:") {
        if link_error(t).is_none() {
            return Some(t.to_string());
        }
        return None;
    }
    if lower.contains("://") || lower.contains(':') {
        return None;
    }
    // Check bare domain with recognized TLD
    let host_part = t.split(['/', '?', '#']).next().unwrap_or("");
    let labels: Vec<&str> = host_part.split('.').collect();
    if labels.len() < 2 {
        return None;
    }
    let tld = labels.last()?.to_ascii_lowercase();
    if !COMMON_TLDS.contains(&tld.as_str()) {
        return None;
    }
    if labels.iter().any(|l| {
        l.is_empty()
            || l.starts_with('-')
            || l.ends_with('-')
            || !l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    }) {
        return None;
    }
    let candidate = format!("https://{t}");
    if link_error(&candidate).is_none() {
        Some(candidate)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_safe_links_and_blocks_dangerous_schemes() {
        assert!(link_error("https://example.com/path").is_none());
        assert!(link_error("mailto:sam@example.com?subject=Hi&body=Test").is_none());
        assert!(link_error("mailto:sam@example.com?attach=/etc/passwd").is_some());
        assert!(link_error("file:///etc/passwd").is_some());
        assert!(link_error("javascript:alert(1)").is_some());
        assert!(link_error("ms-msdt:/id").is_some());
        assert_eq!(instant_link("github.com/trending").as_deref(), Some("https://github.com/trending"));
        assert_eq!(instant_link("Safari"), None);
    }
}
