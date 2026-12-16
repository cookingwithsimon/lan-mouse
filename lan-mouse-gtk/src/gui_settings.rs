//! Frontend-owned settings, persisted as `gui.toml` next to the daemon's
//! `config.toml`. The daemon never reads this file.
//!
//! Loading is deliberately forgiving: a missing or unreadable file, a
//! syntax error, or a key with the wrong type all fall back to the default
//! for the affected keys, so a hand-edited file can never stop the GUI from
//! starting.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use serde::Serialize;

pub(crate) const GUI_FILE_NAME: &str = "gui.toml";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct GuiSettings {
    /// The window close button hides the window to the tray instead of quitting.
    pub close_to_tray: bool,
    /// Minimising the window hides it to the tray.
    pub minimize_to_tray: bool,
    /// Start with the window hidden in the tray.
    pub start_minimized: bool,
}

impl Default for GuiSettings {
    fn default() -> Self {
        Self {
            close_to_tray: true,
            minimize_to_tray: true,
            start_minimized: false,
        }
    }
}

impl GuiSettings {
    pub(crate) fn path(config_dir: &Path) -> PathBuf {
        config_dir.join(GUI_FILE_NAME)
    }

    /// Reads `gui.toml` from `config_dir`, using defaults for anything
    /// missing or invalid.
    pub(crate) fn load(config_dir: &Path) -> Self {
        let path = Self::path(config_dir);
        match fs::read_to_string(&path) {
            Ok(s) => Self::parse(&s, &path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                log::warn!("{path:?}: {e}, using default GUI settings");
                Self::default()
            }
        }
    }

    fn parse(s: &str, path: &Path) -> Self {
        let table = match s.parse::<toml::Table>() {
            Ok(t) => t,
            Err(e) => {
                log::warn!("{path:?}: {e}, using default GUI settings");
                return Self::default();
            }
        };
        let defaults = Self::default();
        let get = |key: &str, default: bool| match table.get(key) {
            None => default,
            Some(toml::Value::Boolean(b)) => *b,
            Some(v) => {
                log::warn!("{path:?}: `{key}` must be true or false, got {v}; using {default}");
                default
            }
        };
        Self {
            close_to_tray: get("close_to_tray", defaults.close_to_tray),
            minimize_to_tray: get("minimize_to_tray", defaults.minimize_to_tray),
            start_minimized: get("start_minimized", defaults.start_minimized),
        }
    }

    /// Writes all keys to `gui.toml` in `config_dir`, creating the
    /// directory if needed.
    pub(crate) fn save(&self, config_dir: &Path) -> io::Result<()> {
        let s = toml::to_string(self).map_err(io::Error::other)?;
        fs::create_dir_all(config_dir)?;
        fs::write(Self::path(config_dir), s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh, empty directory under the system temp dir.
    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lan-mouse-gui-settings-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn defaults() {
        let s = GuiSettings::default();
        assert!(s.close_to_tray);
        assert!(s.minimize_to_tray);
        assert!(!s.start_minimized);
    }

    #[test]
    fn missing_file_is_default() {
        let dir = temp_dir("missing");
        assert_eq!(GuiSettings::load(&dir), GuiSettings::default());
        // loading must not create the file
        assert!(!GuiSettings::path(&dir).exists());
    }

    #[test]
    fn missing_dir_is_default() {
        let dir = temp_dir("missing-dir").join("does-not-exist");
        assert_eq!(GuiSettings::load(&dir), GuiSettings::default());
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = temp_dir("round-trip");
        let s = GuiSettings {
            close_to_tray: false,
            minimize_to_tray: true,
            start_minimized: true,
        };
        s.save(&dir).unwrap();
        assert_eq!(GuiSettings::load(&dir), s);

        let s = GuiSettings {
            close_to_tray: true,
            minimize_to_tray: false,
            start_minimized: false,
        };
        s.save(&dir).unwrap();
        assert_eq!(GuiSettings::load(&dir), s);
    }

    #[test]
    fn save_creates_directory() {
        let dir = temp_dir("create").join("nested");
        GuiSettings::default().save(&dir).unwrap();
        assert_eq!(GuiSettings::load(&dir), GuiSettings::default());
    }

    #[test]
    fn saved_file_uses_documented_keys() {
        let dir = temp_dir("keys");
        GuiSettings::default().save(&dir).unwrap();
        let table: toml::Table = fs::read_to_string(GuiSettings::path(&dir))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(table["close_to_tray"].as_bool(), Some(true));
        assert_eq!(table["minimize_to_tray"].as_bool(), Some(true));
        assert_eq!(table["start_minimized"].as_bool(), Some(false));
        assert_eq!(table.len(), 3);
    }

    #[test]
    fn partial_file_keeps_other_defaults() {
        let s = GuiSettings::parse("start_minimized = true\n", Path::new("gui.toml"));
        assert_eq!(
            s,
            GuiSettings {
                start_minimized: true,
                ..GuiSettings::default()
            }
        );
    }

    #[test]
    fn syntax_error_is_default() {
        let s = GuiSettings::parse("close_to_tray = = nope", Path::new("gui.toml"));
        assert_eq!(s, GuiSettings::default());
    }

    #[test]
    fn wrong_type_falls_back_per_key() {
        let s = GuiSettings::parse(
            "close_to_tray = \"no\"\nminimize_to_tray = false\nunknown = 1\n",
            Path::new("gui.toml"),
        );
        assert_eq!(
            s,
            GuiSettings {
                close_to_tray: true,
                minimize_to_tray: false,
                start_minimized: false,
            }
        );
    }

    #[test]
    fn non_utf8_file_is_default() {
        let dir = temp_dir("binary");
        fs::write(GuiSettings::path(&dir), [0xff, 0xfe, 0x00, 0x80]).unwrap();
        assert_eq!(GuiSettings::load(&dir), GuiSettings::default());
    }
}
