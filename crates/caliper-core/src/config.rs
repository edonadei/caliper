//! Caliper's per-user configuration directory, independent of a project.

use std::ffi::OsString;
use std::path::PathBuf;

/// Return Caliper's per-user configuration directory.
///
/// Honors `APPDATA` on Windows, then `XDG_CONFIG_HOME`, falling back to `~/.config/caliper`.
pub fn config_home() -> PathBuf {
    config_home_with(
        cfg!(windows),
        std::env::var_os("APPDATA"),
        std::env::var_os("XDG_CONFIG_HOME"),
        home_dir(),
    )
}

fn home_dir() -> PathBuf {
    #[cfg(not(windows))]
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home);
        }
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// Pure helper matching `caliper.config.config_home()` for deterministic testing.
pub(crate) fn config_home_with(
    is_windows: bool,
    appdata: Option<OsString>,
    xdg_config_home: Option<OsString>,
    home: PathBuf,
) -> PathBuf {
    if is_windows {
        if let Some(dir) = appdata.filter(|v| !v.is_empty()) {
            return PathBuf::from(dir).join("caliper");
        }
    }
    let base = match xdg_config_home.filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => home.join(".config"),
    };
    base.join("caliper")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_prefers_non_empty_appdata() {
        let got = config_home_with(
            true,
            Some(OsString::from("C:\\Users\\me\\AppData\\Roaming")),
            Some(OsString::from("/xdg")),
            PathBuf::from("/home/me"),
        );
        assert_eq!(
            got,
            PathBuf::from("C:\\Users\\me\\AppData\\Roaming").join("caliper")
        );
    }

    #[test]
    fn windows_empty_appdata_falls_back_to_xdg_or_home() {
        let got = config_home_with(
            true,
            Some(OsString::from("")),
            Some(OsString::from("/xdg")),
            PathBuf::from("/home/me"),
        );
        assert_eq!(got, PathBuf::from("/xdg").join("caliper"));
    }

    #[test]
    fn unix_ignores_appdata_and_uses_xdg() {
        let got = config_home_with(
            false,
            Some(OsString::from("/appdata")),
            Some(OsString::from("/custom/config")),
            PathBuf::from("/home/me"),
        );
        assert_eq!(got, PathBuf::from("/custom/config").join("caliper"));
    }

    #[test]
    fn unix_empty_xdg_falls_back_to_dot_config() {
        let got = config_home_with(
            false,
            None,
            Some(OsString::from("")),
            PathBuf::from("/home/me"),
        );
        assert_eq!(
            got,
            PathBuf::from("/home/me").join(".config").join("caliper")
        );
    }
}
