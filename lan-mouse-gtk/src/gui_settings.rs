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

fn same_path(a: &Path, b: &Path) -> bool {
    let a = a.canonicalize().unwrap_or_else(|_| a.to_owned());
    let b = b.canonicalize().unwrap_or_else(|_| b.to_owned());
    a == b
        || (cfg!(windows)
            && a.as_os_str()
                .as_encoded_bytes()
                .eq_ignore_ascii_case(b.as_os_str().as_encoded_bytes()))
}

impl GuiSettings {
    pub(crate) fn path(config_path: &Path) -> PathBuf {
        let path = config_path.with_file_name(GUI_FILE_NAME);
        if same_path(config_path, &path) {
            config_path.with_file_name("gui-settings.toml")
        } else {
            path
        }
    }

    /// Read settings beside the daemon config, defaulting missing or invalid keys.
    pub(crate) fn load(config_path: &Path) -> Self {
        let path = Self::path(config_path);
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

    /// Save beside the daemon config, creating the directory if needed.
    pub(crate) fn save(&self, config_path: &Path) -> io::Result<()> {
        let s = toml::to_string(self).map_err(io::Error::other)?;
        let path = Self::path(config_path);
        // Even the fallback could be a link to the daemon config.
        if same_path(config_path, &path) {
            return Err(io::Error::other(
                "GUI settings would overwrite daemon config",
            ));
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, s)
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
    fn daemon_named_gui_toml_survives_settings_save() {
        let dir = temp_dir("collision");
        let config = dir.join("gui.toml");
        let original = "port = 4242\n";
        fs::write(&config, original).unwrap();
        let settings = GuiSettings {
            start_minimized: true,
            ..GuiSettings::default()
        };
        settings.save(&config).unwrap();
        assert_eq!(GuiSettings::path(&config), dir.join("gui-settings.toml"));
        assert_eq!(GuiSettings::load(&config), settings);
        assert_eq!(fs::read_to_string(&config).unwrap(), original);
    }

    #[cfg(windows)]
    #[test]
    fn daemon_filename_case_does_not_bypass_collision_check() {
        let dir = temp_dir("case");
        assert_eq!(
            GuiSettings::path(&dir.join("GUI.TOML")),
            dir.join("gui-settings.toml")
        );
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
        let config = temp_dir("missing").join("config.toml");
        assert_eq!(GuiSettings::load(&config), GuiSettings::default());
        // loading must not create the file
        assert!(!GuiSettings::path(&config).exists());
    }

    #[test]
    fn missing_dir_is_default() {
        let config = temp_dir("missing-dir")
            .join("does-not-exist")
            .join("config.toml");
        assert_eq!(GuiSettings::load(&config), GuiSettings::default());
    }

    #[test]
    fn save_then_load_round_trips() {
        let config = temp_dir("round-trip").join("config.toml");
        let s = GuiSettings {
            close_to_tray: false,
            minimize_to_tray: true,
            start_minimized: true,
        };
        s.save(&config).unwrap();
        assert_eq!(GuiSettings::load(&config), s);

        let s = GuiSettings {
            close_to_tray: true,
            minimize_to_tray: false,
            start_minimized: false,
        };
        s.save(&config).unwrap();
        assert_eq!(GuiSettings::load(&config), s);
    }

    #[test]
    fn save_creates_directory() {
        let config = temp_dir("create").join("nested").join("config.toml");
        GuiSettings::default().save(&config).unwrap();
        assert_eq!(GuiSettings::load(&config), GuiSettings::default());
    }

    #[test]
    fn saved_file_uses_documented_keys() {
        let config = temp_dir("keys").join("config.toml");
        GuiSettings::default().save(&config).unwrap();
        let table: toml::Table = fs::read_to_string(GuiSettings::path(&config))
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
        let config = temp_dir("binary").join("config.toml");
        fs::write(GuiSettings::path(&config), [0xff, 0xfe, 0x00, 0x80]).unwrap();
        assert_eq!(GuiSettings::load(&config), GuiSettings::default());
    }
}
