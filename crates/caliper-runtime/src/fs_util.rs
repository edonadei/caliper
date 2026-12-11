//! Private atomic file writes and cross-platform path helpers.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SERIAL: AtomicU64 = AtomicU64::new(0);

/// Atomically write UTF-8 `text` to `path` with mode `0o600` on Unix.
///
/// Creates parent directories if missing, writes to a unique sibling temp file,
/// and renames it into place; removes the temp file on any error.
pub fn write_private(path: &Path, text: &str) -> io::Result<()> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            fs::create_dir_all(p)?;
            p.to_path_buf()
        }
        _ => PathBuf::from("."),
    };
    let serial = TEMP_SERIAL.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{file_name}.{}.{serial}", std::process::id()));

    let result = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut fh = opts.open(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        }
        fh.write_all(text.as_bytes())?;
        fh.flush()?;
        drop(fh);
        fs::rename(&tmp, path)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Return the user's home directory, preferring `HOME` on Unix to match Python `Path.home()`.
pub(crate) fn home_dir() -> PathBuf {
    #[cfg(not(windows))]
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home);
        }
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// Expand a leading `~` or `~/` (or `~\`) component against the user's home directory.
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

/// Return a lexically normalized absolute path WITHOUT following symlinks.
///
/// Mirrors Python `os.path.abspath(path)`.
pub(crate) fn lexical_abspath(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

/// Strip the Windows `\\?\` verbatim prefix added by `fs::canonicalize` so paths work with `git`.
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

/// Resolve symlinks and normalize `.`/`..` like Python `Path.resolve()`, even if the
/// target or final components do not exist.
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

/// Format a path using forward slashes (`/`) for platform-independent matching and keys.
pub(crate) fn to_posix(path: &Path) -> String {
    let mut parts = Vec::new();
    let mut has_root = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => parts.push(p.as_os_str().to_string_lossy().into_owned()),
            Component::RootDir => has_root = true,
            Component::CurDir => parts.push(".".to_string()),
            Component::ParentDir => parts.push("..".to_string()),
            Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
        }
    }
    let joined = parts.join("/");
    if has_root {
        if joined.is_empty() {
            "/".to_string()
        } else if joined.starts_with('/') {
            joined
        } else {
            format!("/{joined}")
        }
    } else {
        joined
    }
}
