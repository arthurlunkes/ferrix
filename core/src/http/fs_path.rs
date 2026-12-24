use std::path::{Path, PathBuf};

/// File systems that open `/PRIVATE` when asked for `/private`. Routes are matched without
/// regard to case there, like nginx does, so a rule on `/private` covers every spelling.
pub const CASELESS: bool = cfg!(any(windows, target_os = "macos"));

/// Joins a decoded URL path to `root`. `None` when the path uses Windows-only syntax that
/// would name another file than the one the route rules saw, or leave `root` altogether
/// (`\`, drive letters, UNC shares, alternate streams, trailing dots, devices, 8.3 names).
/// Nothing is opened before this check, so a UNC path never reaches the network.
pub fn join(root: &Path, url_path: &str) -> Option<PathBuf> {
    let rel = url_path.trim_start_matches('/');
    is_safe(root, rel).then(|| root.join(rel))
}

#[cfg(not(windows))]
pub fn is_safe(_root: &Path, _rel: &str) -> bool {
    true
}

#[cfg(windows)]
pub fn is_safe(root: &Path, rel: &str) -> bool {
    windows_names_ok(rel) && !uses_short_name(root, rel)
}

#[cfg(any(windows, test))]
fn windows_names_ok(path: &str) -> bool {
    path.split('/').all(|seg| {
        matches!(seg, "" | "." | "..")
            || !(seg.ends_with(['.', ' '])
                || seg.chars().any(|c| {
                    c < ' ' || matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
                })
                || is_device(seg))
    })
}

#[cfg(any(windows, test))]
fn is_device(seg: &str) -> bool {
    let stem = seg.split('.').next().unwrap_or(seg).trim_end();
    let upper = stem.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"))
        .is_some_and(|n| {
            let mut c = n.chars();
            matches!(c.next(), Some('0'..='9' | '¹' | '²' | '³')) && c.next().is_none()
        })
}

#[cfg(windows)]
fn uses_short_name(root: &Path, rel: &str) -> bool {
    let mut p = root.to_path_buf();
    for seg in rel.split('/').filter(|s| !s.is_empty()) {
        p.push(seg);
        let candidate = seg
            .split('~')
            .skip(1)
            .any(|t| t.starts_with(|c: char| c.is_ascii_digit()));
        if !candidate {
            continue;
        }
        let Ok(real) = p.canonicalize() else {
            continue;
        };
        if !real
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| caseless_eq(n, seg))
        {
            return true;
        }
    }
    false
}

/// Length of the part of `path` equal to `prefix`, ignoring case.
pub fn caseless_prefix_len(path: &str, prefix: &str) -> Option<usize> {
    let mut chars = path.char_indices();
    for p in prefix.chars() {
        let (_, c) = chars.next()?;
        if c != p && !c.to_lowercase().eq(p.to_lowercase()) {
            return None;
        }
    }
    Some(chars.next().map_or(path.len(), |(i, _)| i))
}

pub fn caseless_eq(a: &str, b: &str) -> bool {
    caseless_prefix_len(a, b) == Some(a.len())
}

/// `path` without the prefix of the route that matched it.
pub fn strip_route_prefix<'a>(path: &'a str, prefix: &str) -> &'a str {
    if let Some(rest) = path.strip_prefix(prefix) {
        return rest;
    }
    if CASELESS {
        if let Some(n) = caseless_prefix_len(path, prefix) {
            return &path[n..];
        }
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_syntax_is_refused() {
        for bad in [
            "private\\secret.txt",
            "sub\\..\\private\\secret.txt",
            "\\\\host\\share\\file",
            "C:/Windows/win.ini",
            "a.txt::$DATA",
            "private::$INDEX_ALLOCATION/secret.txt",
            "private./secret.txt",
            "private /secret.txt",
            "a/.../b",
            "CON",
            "nul.txt",
            "sub/com1.log",
            "LPT¹",
            "a\u{1}b",
        ] {
            assert!(!windows_names_ok(bad), "{bad}");
        }
        for good in [
            "",
            "a.txt",
            "sub/arquivo ção.txt",
            ".well-known/x",
            "console.js",
            "com10.txt",
            "communication/lpt.txt",
            "backup~1.txt",
            "a/../b",
        ] {
            assert!(windows_names_ok(good), "{good}");
        }
    }

    #[test]
    fn caseless_prefix() {
        assert_eq!(caseless_prefix_len("/PRIVATE/x", "/private"), Some(8));
        assert_eq!(caseless_prefix_len("/PRIVÉ/x", "/privé"), Some(7));
        assert_eq!(caseless_prefix_len("/priv", "/private"), None);
        assert!(caseless_eq("/Exact", "/eXact"));
        assert!(!caseless_eq("/exact/", "/exact"));
        assert_eq!(strip_route_prefix("/api/x", "/api"), "/x");
        assert_eq!(strip_route_prefix("/other", "/api"), "/other");
    }

    #[test]
    fn join_stays_below_the_root() {
        let root = Path::new("root");
        assert_eq!(join(root, "/a/b.txt"), Some(root.join("a/b.txt")));
        if cfg!(windows) {
            assert_eq!(join(root, "/\\\\localhost\\C$\\x"), None);
            assert_eq!(join(root, "/C:/x"), None);
        }
    }

    #[cfg(windows)]
    #[test]
    fn short_names_are_refused_but_real_tildes_work() {
        let root = std::env::temp_dir().join(format!("ferrix-83-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("privatefolder")).unwrap();
        std::fs::write(root.join("privatefolder/x.txt"), "x").unwrap();
        std::fs::write(root.join("backup~1.txt"), "x").unwrap();
        assert!(join(&root, "/backup~1.txt").is_some());
        assert!(join(&root, "/BACKUP~1.txt").is_some());
        if root.join("PRIVAT~1").exists() {
            assert!(join(&root, "/PRIVAT~1/x.txt").is_none());
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
