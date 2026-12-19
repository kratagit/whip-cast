//! `config.json` shared with the C# WhipCast: same location, same keys, same defaults.
//!
//! The file is kept as a JSON object and only the keys this app edits are overwritten on save,
//! so anything else in it (a field added by a newer C# build) survives a save from here.

use std::path::PathBuf;

use serde_json::{Map, Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub offset_x: i64,
    pub offset_y: i64,
    pub margin_right: i64,
    pub margin_bottom: i64,
}

impl Default for Placement {
    /// Tuned for Discord's chrome, as in `Config.cs`.
    fn default() -> Self {
        Self { offset_x: 325, offset_y: 38, margin_right: 8, margin_bottom: 66 }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub attach_to_window: bool,
    pub stream_url: String,
    pub hotkey_toggle_stream: String,
    pub hotkey_toggle_mode: String,
    pub placement: Placement,
    pub presets: [Placement; 3],
}

impl Default for Config {
    fn default() -> Self {
        Self {
            attach_to_window: false,
            stream_url: "http://192.168.8.122:8889/stream".into(),
            hotkey_toggle_stream: "f7+f8".into(),
            hotkey_toggle_mode: "f8+f9".into(),
            placement: Placement::default(),
            presets: [Placement::default(); 3],
        }
    }
}

pub fn path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_default();
    base.join("whip-cast").join("config.json")
}

fn placement_from(obj: &Map<String, Value>, fallback: Placement) -> Placement {
    let int = |key: &str, default: i64| obj.get(key).and_then(Value::as_i64).unwrap_or(default);
    Placement {
        offset_x: int("OFFSET_X", fallback.offset_x),
        offset_y: int("OFFSET_Y", fallback.offset_y),
        margin_right: int("MARGIN_RIGHT", fallback.margin_right),
        margin_bottom: int("MARGIN_BOTTOM", fallback.margin_bottom),
    }
}

fn placement_into(obj: &mut Map<String, Value>, p: Placement) {
    obj.insert("OFFSET_X".into(), json!(p.offset_x));
    obj.insert("OFFSET_Y".into(), json!(p.offset_y));
    obj.insert("MARGIN_RIGHT".into(), json!(p.margin_right));
    obj.insert("MARGIN_BOTTOM".into(), json!(p.margin_bottom));
}

/// The parsed file plus the raw object it came from, so a save can preserve unknown keys.
pub struct Store {
    pub config: Config,
    raw: Map<String, Value>,
}

impl Store {
    /// Like `ConfigManager.Load`: any problem means defaults.
    pub fn load() -> Self {
        let raw = std::fs::read_to_string(path())
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default();
        let d = Config::default();
        let text = |key: &str, default: &str| {
            raw.get(key).and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| default.to_owned())
        };
        let presets_obj = raw.get("PRESETS").and_then(Value::as_object);
        let preset = |i: usize| {
            presets_obj
                .and_then(|p| p.get(&(i + 1).to_string()))
                .and_then(Value::as_object)
                .map(|o| placement_from(o, Placement::default()))
                .unwrap_or_default()
        };
        let config = Config {
            attach_to_window: raw.get("ATTACH_TO_WINDOW").and_then(Value::as_bool).unwrap_or(d.attach_to_window),
            stream_url: text("STREAM_URL", &d.stream_url),
            hotkey_toggle_stream: text("HOTKEY_TOGGLE_STREAM", &d.hotkey_toggle_stream),
            hotkey_toggle_mode: text("HOTKEY_TOGGLE_MODE", &d.hotkey_toggle_mode),
            placement: placement_from(&raw, d.placement),
            presets: [preset(0), preset(1), preset(2)],
        };
        Self { config, raw }
    }

    /// The JSON as `Save` would write it (pretty-printed, all keys).
    pub fn to_json(&self) -> String {
        let mut obj = self.raw.clone();
        let c = &self.config;
        obj.insert("ATTACH_TO_WINDOW".into(), json!(c.attach_to_window));
        obj.insert("STREAM_URL".into(), json!(c.stream_url));
        obj.insert("HOTKEY_TOGGLE_STREAM".into(), json!(c.hotkey_toggle_stream));
        obj.insert("HOTKEY_TOGGLE_MODE".into(), json!(c.hotkey_toggle_mode));
        placement_into(&mut obj, c.placement);
        let mut presets = obj.get("PRESETS").and_then(Value::as_object).cloned().unwrap_or_default();
        for (i, p) in c.presets.iter().enumerate() {
            let mut entry = presets.get(&(i + 1).to_string()).and_then(Value::as_object).cloned().unwrap_or_default();
            placement_into(&mut entry, *p);
            presets.insert((i + 1).to_string(), Value::Object(entry));
        }
        obj.insert("PRESETS".into(), Value::Object(presets));
        serde_json::to_string_pretty(&Value::Object(obj)).unwrap_or_default()
    }

    pub fn save(&mut self) -> std::io::Result<()> {
        let json = self.to_json();
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, &json)?;
        if let Ok(Value::Object(m)) = serde_json::from_str(&json) {
            self.raw = m;
        }
        Ok(())
    }
}
