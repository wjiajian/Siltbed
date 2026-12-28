//! Persistent appearance theme preference stored in the desktop app's own config directory
//! (§6.1, §12.1).
//!
//! Because the Tauri webview runs in incognito mode, UI preferences cannot rely on browser
//! storage. This file stores ONLY the theme option (`system`, `light`, `dark`) and never any
//! memory or transcript content. Unreadable or corrupted files safely fall back to `System`.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tauri::Theme;

const APPEARANCE_FILE_NAME: &str = "appearance.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePreference {
    pub const fn to_tauri_theme(self) -> Option<Theme> {
        match self {
            Self::System => None,
            Self::Light => Some(Theme::Light),
            Self::Dark => Some(Theme::Dark),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppearanceSettings {
    theme: ThemePreference,
}

pub fn appearance_file_path(config_dir: &Path) -> PathBuf {
    config_dir.join(APPEARANCE_FILE_NAME)
}

/// Load saved theme preference from `config_dir/appearance.json`.
/// Any missing, unreadable, malformed, or unrecognized file defaults to [`ThemePreference::System`].
pub fn load_theme(config_dir: &Path) -> ThemePreference {
    let path = appearance_file_path(config_dir);
    let Ok(raw) = fs::read_to_string(&path) else {
        return ThemePreference::System;
    };
    serde_json::from_str::<AppearanceSettings>(&raw)
        .map_or(ThemePreference::System, |settings| settings.theme)
}

/// Persist theme preference atomically into `config_dir/appearance.json`.
pub fn save_theme(config_dir: &Path, theme: ThemePreference) -> Result<(), std::io::Error> {
    fs::create_dir_all(config_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(config_dir, fs::Permissions::from_mode(0o700));
    }

    let payload = serde_json::to_vec_pretty(&AppearanceSettings { theme })
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;

    let target = appearance_file_path(config_dir);
    let tmp = config_dir.join(format!("{APPEARANCE_FILE_NAME}.tmp.{}", std::process::id()));

    {
        let mut file = fs::File::create(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        file.write_all(&payload)?;
        file.sync_all()?;
    }

    fs::rename(&tmp, &target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_corrupt_appearance_defaults_to_system() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(load_theme(dir.path()), ThemePreference::System);

        fs::write(appearance_file_path(dir.path()), "{not valid json").expect("write corrupt");
        assert_eq!(load_theme(dir.path()), ThemePreference::System);

        fs::write(appearance_file_path(dir.path()), r#"{"theme":"neon"}"#).expect("write unknown");
        assert_eq!(load_theme(dir.path()), ThemePreference::System);

        fs::write(
            appearance_file_path(dir.path()),
            r#"{"theme":"dark","extra":true}"#,
        )
        .expect("write extra field");
        assert_eq!(load_theme(dir.path()), ThemePreference::System);
    }

    #[test]
    fn save_and_reload_all_theme_variants() {
        let dir = tempfile::tempdir().expect("tempdir");
        for pref in [
            ThemePreference::Light,
            ThemePreference::Dark,
            ThemePreference::System,
        ] {
            save_theme(dir.path(), pref).expect("save theme");
            assert_eq!(load_theme(dir.path()), pref);
        }

        let raw = fs::read_to_string(appearance_file_path(dir.path())).expect("read saved file");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(parsed, serde_json::json!({ "theme": "system" }));
    }

    #[test]
    fn theme_maps_to_tauri_window_theme() {
        assert_eq!(ThemePreference::System.to_tauri_theme(), None);
        assert_eq!(ThemePreference::Light.to_tauri_theme(), Some(Theme::Light));
        assert_eq!(ThemePreference::Dark.to_tauri_theme(), Some(Theme::Dark));
    }
}
