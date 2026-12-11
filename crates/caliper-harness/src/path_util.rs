//! Shared filesystem and string helpers internal to `caliper-harness`.

use std::fs;
use std::path::{Component, Path, PathBuf};

/// Return the operator's home directory, preferring `HOME` on Unix (matching Python `Path.home()`).
pub(crate) fn home_dir() -> PathBuf {
    #[cfg(not(windows))]
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home);
        }
    }
    #[cfg(windows)]
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        if !profile.is_empty() {
            return PathBuf::from(profile);
        }
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// Expand a leading `~` or `~/` (or `~\`) component against the operator's home directory.
pub(crate) fn expand_tilde(path: &Path) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path.to_path_buf();
    };
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return home_dir().join(rest);
    }
    path.to_path_buf()
}

fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(raw) = path.to_str() {
            if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = raw.strip_prefix(r"\\?\") {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

/// Resolve symlinks and `.`/`..` like Python `Path.resolve()`, even when trailing parts don't exist.
pub(crate) fn resolve_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    if let Ok(canon) = fs::canonicalize(&abs) {
        return strip_windows_verbatim(canon);
    }
    strip_windows_verbatim(resolve_components(&abs, 0))
}

fn resolve_components(path: &Path, depth: usize) -> PathBuf {
    const MAX_SYMLINK_DEPTH: usize = 40;
    let mut acc = PathBuf::new();
    let comps: Vec<Component<'_>> = path.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        match comp {
            Component::Prefix(p) => acc.push(p.as_os_str()),
            Component::RootDir => acc.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if let Ok(canon) = fs::canonicalize(&acc) {
                    acc = strip_windows_verbatim(canon);
                }
                acc.pop();
            }
            Component::Normal(seg) => {
                acc.push(seg);
                if let Ok(meta) = fs::symlink_metadata(&acc) {
                    if meta.file_type().is_symlink() && depth < MAX_SYMLINK_DEPTH {
                        if let Ok(target) = fs::read_link(&acc) {
                            let base = if target.is_absolute() {
                                target
                            } else {
                                acc.parent().unwrap_or_else(|| Path::new("")).join(target)
                            };
                            let mut combined = base;
                            for rest in &comps[idx + 1..] {
                                combined.push(rest.as_os_str());
                            }
                            return resolve_components(&combined, depth + 1);
                        }
                    } else if let Ok(canon) = fs::canonicalize(&acc) {
                        acc = strip_windows_verbatim(canon);
                    }
                }
            }
        }
    }
    acc
}

/// Lexically normalize a path (removing `.` and collapsing `..`) without touching the filesystem.
pub(crate) fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

/// Return the prefix of `s` containing at most `max_chars` Unicode scalar values.
pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &s[..byte_idx],
        None => s,
    }
}

/// Return the suffix of `s` containing at most `max_chars` Unicode scalar values (Python `s[-n:]`).
pub(crate) fn tail_chars(s: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s;
    }
    match s.char_indices().nth(count - max_chars) {
        Some((byte_idx, _)) => &s[byte_idx..],
        None => s,
    }
}

/// Shell-quote an argv list like Python `shlex.join`.
pub(crate) fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'%' | b'+' | b',' | b'-' | b'.' | b'/' | b':' | b'=' | b'@' | b'_' | b'^'
            )
    });
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}
