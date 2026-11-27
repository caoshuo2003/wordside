//! Preferences in `%APPDATA%\local.wordside.dictionary.api-preview\settings.json`, the file
//! 0.2.0 writes. Each field is read on its own, so one bad value never resets the others, and
//! fields this version doesn't use (palette, popup_size, close_behavior, ...) are written back
//! untouched so going back to 0.2.0 loses nothing.
use serde_json::{json, Map, Value};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

/// Changing it would lose every user's settings; it is the folder 0.2.0 used.
pub(crate) const IDENTIFIER: &str = "local.wordside.dictionary.api-preview";
pub const DEFAULT_HOTKEY: &str = crate::capture::shortcut::DEFAULT_HOTKEY;
const THEMES: [&str; 3] = ["system", "light", "dark"];
const KNOWN: [&str; 4] = ["enabled", "theme", "lookup_hotkey", "card_scale"];

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// Automatic lookup on selection. On by default since 0.4.0 (PRD D-4); a file that
    /// says off stays off.
    pub enabled: bool,
    /// `system` (自动), `light` or `dark`; see [`Appearance`].
    pub theme: String,
    /// Empty means the shortcut is turned off.
    pub lookup_hotkey: String,
    /// How big the card is drawn, 0.8 to 1.4 (PRD 2.4 “卡片大小”). New in 0.4.0; a file
    /// without it is 1.0. 0.2.0's `popup_size` is a different setting and stays untouched.
    pub card_scale: f32,
    /// Everything else in the file, kept as it was.
    other: Map<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            theme: "system".into(),
            lookup_hotkey: DEFAULT_HOTKEY.into(),
            card_scale: crate::size::DEFAULT,
            other: Map::new(),
        }
    }
}

/// The settings page's 外观 (PRD 2.4): the card follows what is behind it unless fixed.
/// 0.3.x wrote `system` by default, so it reads as 自动; a 0.3.x choice of light or dark
/// stays fixed (maintainer, 2026-11-27).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Appearance {
    Light,
    Dark,
    Auto,
}

impl Appearance {
    /// The dots' order on the page: 浅、深、自动.
    pub const ALL: [Appearance; 3] = [Appearance::Light, Appearance::Dark, Appearance::Auto];

    pub fn from_setting(theme: &str) -> Self {
        match theme {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::Auto,
        }
    }

    pub fn setting(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
            Self::Auto => "system",
        }
    }
}

impl Settings {
    pub fn appearance(&self) -> Appearance {
        Appearance::from_setting(&self.theme)
    }

    pub fn decode(bytes: &[u8]) -> Self {
        let defaults = Self::default();
        let Ok(Value::Object(mut fields)) = serde_json::from_slice::<Value>(bytes) else {
            return defaults;
        };
        let enabled = fields
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(defaults.enabled);
        let theme = fields
            .get("theme")
            .and_then(Value::as_str)
            .filter(|theme| THEMES.contains(theme))
            .map_or(defaults.theme, str::to_owned);
        let lookup_hotkey = fields
            .get("lookup_hotkey")
            .and_then(Value::as_str)
            .map_or(defaults.lookup_hotkey, str::to_owned);
        let card_scale = fields
            .get("card_scale")
            .and_then(Value::as_f64)
            .map_or(defaults.card_scale, |scale| {
                crate::size::settle(scale as f32)
            });
        for key in KNOWN {
            fields.remove(key);
        }
        Self {
            enabled,
            theme,
            lookup_hotkey,
            card_scale,
            other: fields,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut fields = self.other.clone();
        fields.insert("enabled".into(), json!(self.enabled));
        fields.insert("theme".into(), json!(self.theme));
        fields.insert("lookup_hotkey".into(), json!(self.lookup_hotkey));
        // Saved as whole percents over 100, so the file reads 0.85, not 0.8500000238.
        let percent = (crate::size::settle(self.card_scale) * 100.0).round() as f64;
        fields.insert("card_scale".into(), json!(percent / 100.0));
        serde_json::to_vec_pretty(&Value::Object(fields)).unwrap_or_default()
    }
}

pub fn path() -> Option<PathBuf> {
    let roaming = std::env::var_os("APPDATA")?;
    Some(
        PathBuf::from(roaming)
            .join(IDENTIFIER)
            .join("settings.json"),
    )
}

/// A missing or unreadable file gives the defaults.
pub fn load(path: &Path) -> Settings {
    fs::read(path)
        .map(|bytes| Settings::decode(&bytes))
        .unwrap_or_default()
}

/// Writes a temporary file beside the target and renames it over, so a crash mid-write
/// leaves the previous settings intact.
pub fn save(path: &Path, settings: &Settings) -> io::Result<()> {
    let folder = path
        .parent()
        .ok_or_else(|| io::Error::other("settings folder unavailable"))?;
    fs::create_dir_all(folder)?;
    let temporary = folder.join(format!(".settings-{}.tmp", std::process::id()));
    let written = (|| {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(&settings.encode())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("wordside-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        folder
    }

    // Ported from 0.2.0 `close_preference_migrates_without_resetting_other_settings`.
    #[test]
    fn odd_values_in_other_fields_never_reset_the_preferences() {
        for value in [
            json!(null),
            json!("unknown"),
            json!(123),
            json!({"obsolete":true}),
        ] {
            let data = json!({"enabled":true,"theme":"dark","palette":"blue","lookup_hotkey":"Alt+D","popup_size":{"width":520,"height":640},"close_behavior":value});
            let settings = Settings::decode(&serde_json::to_vec(&data).unwrap());
            assert!(settings.enabled);
            assert_eq!(settings.theme, "dark");
            assert_eq!(settings.lookup_hotkey, "Alt+D");
            assert_eq!(settings.other["close_behavior"], value, "kept for 0.2.0");
            assert_eq!(settings.other["popup_size"]["width"], 520);
        }
        let short = Settings::decode(br#"{"enabled":true,"lookup_hotkey":"Alt+D"}"#);
        assert!(short.enabled);
        assert_eq!(short.theme, "system");
    }

    // Ported from 0.2.0 `close_preference_is_atomic_and_survives_file_reload`.
    #[test]
    fn saving_is_atomic_and_survives_a_reload() {
        let folder = folder("atomic");
        let config = folder.join("settings.json");
        let mut settings = Settings::decode(br#"{"enabled":true,"theme":"dark","palette":"lavender","lookup_hotkey":"Alt+D","popup_size":{"width":520,"height":640},"close_behavior":"exit"}"#);
        for theme in ["light", "system"] {
            settings.theme = theme.into();
            save(&config, &settings).unwrap();
            let read = load(&config);
            assert_eq!(read, settings);
            assert_eq!(read.other["palette"], "lavender");
            assert_eq!(read.other["close_behavior"], "exit");
            assert_eq!(read.other["popup_size"]["height"], 640);
        }
        assert_eq!(
            fs::read_dir(&folder).unwrap().count(),
            1,
            "temporary settings files are cleaned up"
        );
        fs::remove_dir_all(folder).unwrap();
    }

    // Ported from 0.2.0 `popup_size_survives_restart_without_resetting_old_preferences`.
    #[test]
    fn popup_size_survives_a_restart_without_resetting_old_preferences() {
        let legacy =
            Settings::decode(br#"{"enabled":true,"theme":"dark","lookup_hotkey":"Alt+D"}"#);
        assert!(!legacy.other.contains_key("popup_size"));
        let settings = Settings::decode(br#"{"enabled":true,"theme":"dark","palette":"blue","lookup_hotkey":"Alt+D","popup_size":{"width":520,"height":640}}"#);
        let again = Settings::decode(&settings.encode());
        assert_eq!(again.other["popup_size"], json!({"width":520,"height":640}));
        assert!(again.enabled);
        assert_eq!(again.lookup_hotkey, "Alt+D");
        assert_eq!(again.other["palette"], "blue");
        for size in [
            json!(null),
            json!({"width":"bad","height":-1}),
            json!({"width":999999,"height":0}),
        ] {
            let data =
                json!({"enabled":true,"theme":"dark","lookup_hotkey":"Alt+D","popup_size":size});
            let read = Settings::decode(&serde_json::to_vec(&data).unwrap());
            assert!(read.enabled);
            assert_eq!(read.lookup_hotkey, "Alt+D");
            assert_eq!(
                read.other["popup_size"], size,
                "0.2.0 still validates it itself"
            );
        }
    }

    #[test]
    fn a_wrongly_typed_field_falls_back_alone() {
        let settings = Settings::decode(
            br#"{"enabled":"yes","theme":"purple","lookup_hotkey":7,"palette":"stone"}"#,
        );
        assert_eq!(
            (
                settings.enabled,
                settings.theme.as_str(),
                settings.lookup_hotkey.as_str()
            ),
            (true, "system", DEFAULT_HOTKEY)
        );
        assert_eq!(settings.other["palette"], "stone");
        for broken in [&b""[..], b"not json", b"[1,2]", b"null"] {
            assert_eq!(Settings::decode(broken), Settings::default());
        }
    }

    // Catches: the card size lost on restart, an odd value resetting other settings, and a
    // value outside 80–140% being used as it is.
    #[test]
    fn the_card_size_survives_a_restart_and_odd_values_fall_back() {
        let legacy =
            Settings::decode(br#"{"enabled":true,"popup_size":{"width":520,"height":640}}"#);
        assert_eq!(legacy.card_scale, 1.0, "files from before 0.4.0");
        let mut settings = legacy.clone();
        settings.card_scale = 0.85;
        let encoded = settings.encode();
        let text = String::from_utf8(encoded.clone()).unwrap();
        assert!(text.contains("\"card_scale\": 0.85"), "{text}");
        let again = Settings::decode(&encoded);
        assert_eq!(again.card_scale, 0.85);
        assert_eq!(
            again.other["popup_size"]["width"], 520,
            "0.2.0's size untouched"
        );
        assert!(again.enabled);
        for (value, expected) in [
            (json!("big"), 1.0),
            (json!(3.0), 1.4),
            (json!(0.1), 0.8),
            (json!(1.234), 1.23),
        ] {
            let data = json!({"enabled":true,"card_scale":value});
            let read = Settings::decode(&serde_json::to_vec(&data).unwrap());
            assert!((read.card_scale - expected).abs() < 1e-4, "{value}");
            assert!(read.enabled);
            assert!(!read.other.contains_key("card_scale"));
        }
    }

    #[test]
    fn a_turned_off_shortcut_stays_off() {
        let settings = Settings::decode(br#"{"lookup_hotkey":""}"#);
        assert_eq!(settings.lookup_hotkey, "");
        assert_eq!(Settings::decode(&settings.encode()).lookup_hotkey, "");
    }

    #[test]
    fn a_missing_file_gives_the_defaults() {
        assert_eq!(
            load(&folder("missing").join("settings.json")),
            Settings::default()
        );
    }

    #[test]
    fn settings_live_where_0_2_0_kept_them() {
        let path = path().unwrap();
        assert!(path.ends_with(r"local.wordside.dictionary.api-preview\settings.json"));
    }

    // Catches: the 0.4.0 default (D-4) not applied, or applied over a file that says off.
    #[test]
    fn auto_lookup_is_on_by_default_but_a_saved_off_stays_off() {
        assert!(Settings::default().enabled);
        assert!(Settings::decode(br#"{"theme":"dark"}"#).enabled);
        assert!(Settings::decode(b"").enabled);
        assert!(!Settings::decode(br#"{"enabled":false}"#).enabled);
    }

    // Catches: 0.3.x's default `system` not read as 自动, a 0.3.x light or dark reset, or
    // the dots written back as anything 0.2.0 can't read.
    #[test]
    fn the_appearance_reads_and_writes_the_old_theme_field() {
        for (theme, appearance) in [
            ("system", Appearance::Auto),
            ("light", Appearance::Light),
            ("dark", Appearance::Dark),
        ] {
            let read = Settings::decode(format!(r#"{{"theme":"{theme}"}}"#).as_bytes());
            assert_eq!(read.appearance(), appearance);
            assert_eq!(appearance.setting(), theme);
        }
        assert_eq!(Settings::default().appearance(), Appearance::Auto);
        assert_eq!(Appearance::from_setting("purple"), Appearance::Auto);
        assert_eq!(
            Appearance::ALL,
            [Appearance::Light, Appearance::Dark, Appearance::Auto]
        );
    }
}
