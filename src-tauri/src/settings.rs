use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Runtime};
use toml_edit::{DocumentMut, Item, Value};

use crate::error::ApiError;
use crate::store;

/// Set when `settings.toml` could not be parsed and the user is running on the fallback
/// chain. The frontend asks once and shows a single toast.
pub static CONFIG_REJECTED: AtomicBool = AtomicBool::new(false);

/// Set when `settings.toml` (and its backup) existed but could not be read. Nothing is
/// written in that case: the file is intact, only temporarily inaccessible, and replacing
/// it with the template would discard the user's configuration.
static LOAD_FAILED: AtomicBool = AtomicBool::new(false);

/// Whether [`load`] had to fall back to defaults because the file could not be read.
pub fn load_failed() -> bool {
    LOAD_FAILED.load(Ordering::Relaxed)
}

/// Schema version written to `settings.toml`. Files without the key are version 0 and get
/// the one-time migrations below; `normalize` then stamps the current version.
const SETTINGS_VERSION: u32 = 1;
/// The 8 KB text-preview default shipped before version 1. It was too small to show more
/// than a few CSV/code lines, so that exact legacy value is treated as "unset" once.
const LEGACY_PREVIEW_TEXT_KB: u32 = 8;
const DEFAULT_PREVIEW_TEXT_KB: u32 = 256;

/// User-added quick-access entry.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct QuickPlace {
    pub name: String,
    pub path: String,
}

/// Program used to preview an extension FlowDir cannot render itself.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ExternalPreview {
    /// Lower-case extension without the dot, e.g. `docx`.
    pub ext: String,
    /// Command line; `{path}` is replaced with the selected file, appended when absent.
    pub command: String,
}

/// Paint rule for file lists; `pattern` is a glob (`*`, `?`) or a plain substring.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ColorRule {
    pub pattern: String,
    /// `#rrggbb`; empty keeps the theme's text color.
    pub foreground: String,
    /// `#rrggbb`; empty means no highlight background.
    pub background: String,
    /// Also paint matching directories.
    pub folders: bool,
}

/// Rebound key combination; only ids the user changed are stored, defaults live in the UI.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ShortcutOverride {
    pub id: String,
    /// Canonical combination such as `ctrl+shift+f`.
    pub keys: String,
}

/// Parsed settings kept in memory so previews do not re-read the TOML on every selection.
#[derive(Default)]
pub struct SettingsCache(Mutex<Option<Arc<Settings>>>);

impl SettingsCache {
    pub fn get<R: Runtime>(&self, app: &AppHandle<R>) -> Arc<Settings> {
        let mut slot = self.0.lock().unwrap();
        slot.get_or_insert_with(|| Arc::new(load(app))).clone()
    }

    pub fn set(&self, settings: Settings) {
        *self.0.lock().unwrap() = Some(Arc::new(settings));
    }
}
/// Deserializes a u32 from either an integer, a floating-point number (rounded), or a string.
/// This prevents IPC serialization errors when frontend math produces fractional pixel widths.
pub(crate) fn deserialize_lenient_u32<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct LenientU32Visitor;

    impl<'de> serde::de::Visitor<'de> for LenientU32Visitor {
        type Value = u32;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("an integer, floating point, or numeric string convertible to u32")
        }

        fn visit_u64<E>(self, value: u64) -> Result<u32, E>
        where
            E: serde::de::Error,
        {
            u32::try_from(value).map_err(serde::de::Error::custom)
        }

        fn visit_i64<E>(self, value: i64) -> Result<u32, E>
        where
            E: serde::de::Error,
        {
            if value < 0 {
                return Ok(0);
            }
            u32::try_from(value).map_err(serde::de::Error::custom)
        }

        fn visit_f64<E>(self, value: f64) -> Result<u32, E>
        where
            E: serde::de::Error,
        {
            if value.is_nan() || value <= 0.0 {
                Ok(0)
            } else if value >= u32::MAX as f64 {
                Ok(u32::MAX)
            } else {
                Ok(value.round() as u32)
            }
        }

        fn visit_str<E>(self, v: &str) -> Result<u32, E>
        where
            E: serde::de::Error,
        {
            if let Ok(val) = v.parse::<u32>() {
                return Ok(val);
            }
            if let Ok(val) = v.parse::<f64>() {
                if val.is_nan() || val <= 0.0 {
                    return Ok(0);
                }
                if val >= u32::MAX as f64 {
                    return Ok(u32::MAX);
                }
                return Ok(val.round() as u32);
            }
            Err(serde::de::Error::custom(format!("invalid u32 numeric value: {v}")))
        }
    }

    deserializer.deserialize_any(LenientU32Visitor)
}


#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    /// `settings.toml` schema version; absent files deserialize as 0.
    pub settings_version: u32,
    pub language: String,
    pub theme: String,
    /// Preview panel visibility on startup.
    pub preview_open: bool,
    /// New panes start with hidden/system entries visible.
    pub show_hidden: bool,
    /// Use Everything as the search provider when available.
    pub use_everything: bool,
    /// Sidebar (quick access + drives) visibility.
    pub sidebar_open: bool,
    /// Sidebar width in px while open; drag-resizable in the UI.
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub sidebar_width: u32,
    /// Preview panel width in px while open; drag-resizable in the UI.
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub preview_width: u32,
    /// Extra quick-access entries appended after the built-in ones.
    pub custom_places: Vec<QuickPlace>,
    /// Keys of built-in quick-access entries the user removed.
    pub hidden_places: Vec<String>,
    /// Per-extension preview programs for formats the built-in previewer cannot render.
    pub external_preview: Vec<ExternalPreview>,
    /// Color/highlight rules for file lists, evaluated in order.
    pub color_rules: Vec<ColorRule>,
    /// Rebound shortcuts; absent ids keep their defaults.
    pub shortcuts: Vec<ShortcutOverride>,
    /// WebView2 hardware compositing. Takes effect on the next launch because the
    /// argument is fixed when the browser process is created.
    pub gpu_accel: bool,
    /// Reclaims WebView2 memory by parking the renderer while minimized. Default false to avoid resume hangs.
    pub reclaim_memory: bool,
    /// Automatic update check interval in hours; `0` disables background checks and
    /// leaves only the manual button in Settings.
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub update_interval_hours: u32,
    /// System notification when a long operation finishes in the background.
    pub notify_ops: bool,
    /// Diagnostic log verbosity: error | warn | info | debug.
    pub log_level: String,
    /// Single UI font family, assembled into a stack by the frontend.
    pub font_family: String,
    /// Base UI font size in px; drives the rem scale of the whole interface.
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub font_size: u32,
    /// Tab-strip font family; empty inherits `font_family`.
    pub tab_font_family: String,
    /// Tab-strip font size in px; drives the strip height and tab icons.
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub tab_font_size: u32,
    /// File-list font family; empty inherits `font_family`.
    pub list_font_family: String,
    /// File-list font size in px; drives rows, columns and icons.
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub list_font_size: u32,
    /// Navigation-bar font family; empty inherits `font_family`.
    pub nav_font_family: String,
    /// Navigation-bar font size in px; drives its controls.
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub nav_font_size: u32,
    /// File and drive list icon size in px (14–32).
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub icon_size: u32,
    /// File/folder icon style: system | flat | material | catppuccin.
    pub icon_theme: String,
    /// File-list name column width in px at the default font size; `0` fills the pane and
    /// leaves no gutter, any other value leaves the rest of the row blank.
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub list_name_width: u32,
    /// File-list size column width in px at the default font size; drag-resizable.
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub list_size_width: u32,
    /// File-list modified column width in px at the default font size; drag-resizable.
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub list_time_width: u32,
    /// Drive overview capacity column width in px at the default font size; drag-resizable.
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub drive_capacity_width: u32,
    /// Drive overview free-space column width in px at the default font size; drag-resizable.
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub drive_free_width: u32,
    /// File-list "size" column visibility.
    pub list_col_size: bool,
    /// File-list "type" column visibility.
    pub list_col_type: bool,
    /// File-list "modified" column visibility.
    pub list_col_time: bool,
    /// File-list "type" column width in px at the default font size; drag-resizable.
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub list_type_width: u32,
    /// Undo/redo history depth, 1–100.
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub undo_limit: u32,
    /// Largest file the preview will read, in MB (1–4096).
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub preview_max_file_mb: u32,
    /// Largest width/height a rendered image or PDF page may use (256–16384).
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub preview_max_dimension: u32,
    /// How much of a text file is shown, in KB (1–4096).
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub preview_text_kb: u32,
    /// Reopened-tab stack depth (1–50); `Ctrl+Shift+T` walks it.
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub closed_tab_limit: u32,
    /// Restore the previous tab set on launch.
    pub restore_tabs_on_start: bool,
    /// Middle-click / Ctrl+click on a folder opens it in a background tab.
    pub new_tab_on_middle_click: bool,
    /// Duplicate-scan worker threads; 0 picks `min(4, cores / 2)`.
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub dup_concurrency: u32,
    /// Read-rate cap for duplicate scans in MB/s; 0 means unlimited.
    #[serde(deserialize_with = "deserialize_lenient_u32")]
    pub dup_max_mb_per_sec: u32,
    /// Directory names the duplicate scan never descends into.
    pub dup_exclude: Vec<String>,
    /// Delete/move/rename on these paths (or their ancestors) is refused outright.
    #[serde(default = "default_protect_block")]
    pub protect_block: Vec<String>,
    /// Delete/move/rename on these paths requires a typed confirmation.
    #[serde(default = "default_protect_confirm")]
    pub protect_confirm: Vec<String>,
    /// Named WebDAV servers shown in the sidebar. Passwords live in Windows Credential
    /// Manager, keyed by [`WebdavConnection::id`], and never enter this file.
    pub webdav: Vec<WebdavConnection>,
    /// Global hotkey switch; the combination itself is in `global_hotkey`.
    pub hotkey_enabled: bool,
    /// Canonical combination such as `ctrl+alt+f`; recorded by the settings page.
    pub global_hotkey: String,
    /// "Open with FlowDir" entries in Explorer's file and folder context menus.
    pub context_menu: bool,
    /// Adds FlowDir to the "Open with" list for folders and drives; never the default verb.
    pub associate_folders: bool,
    /// HKCU Run entry, written as `"<exe>" --autostart`.
    pub autostart: bool,
    /// With `autostart`, launch without showing the main window.
    pub autostart_minimized: bool,
}

/// One WebDAV server. `id` is the stable key used in `webdav://<id>/…` paths and in the
/// credential-manager target; renaming the display name must not change it, or open tabs
/// and saved passwords would lose their server.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct WebdavConnection {
    pub id: String,
    pub name: String,
    /// Absolute `http(s)://host[:port]/base` URL, without a trailing slash.
    pub url: String,
    pub username: String,
    /// Optional folder under `url` that becomes the virtual root; no leading/trailing slash.
    pub root: String,
    /// Accept self-signed/expired certificates. Scoped to this connection, never global.
    /// The alias keeps the on-disk spelling snake_case like the rest of `settings.toml`,
    /// while the IPC payload stays camelCase.
    #[serde(alias = "insecure_tls")]
    pub insecure_tls: bool,
}

fn default_language() -> String {
    "zh-CN".to_string()
}

fn default_theme() -> String {
    "system".to_string()
}

fn default_font_family() -> String {
    "Segoe UI Variable Text".to_string()
}

fn default_font_size() -> u32 {
    13
}

fn default_tab_font_size() -> u32 {
    12
}

fn default_list_font_size() -> u32 {
    13
}

fn default_nav_font_size() -> u32 {
    12
}

fn default_icon_size() -> u32 {
    20
}

/// `0` means "fill the pane"; the list then has no blank gutter on the right.
fn default_list_name_width() -> u32 {
    0
}

fn default_list_size_width() -> u32 {
    96
}

fn default_list_time_width() -> u32 {
    142
}

fn default_drive_capacity_width() -> u32 {
    150
}

fn default_drive_free_width() -> u32 {
    84
}

fn default_list_type_width() -> u32 {
    88
}

const FONT_SIZE_MIN: u32 = 12;
const FONT_SIZE_MAX: u32 = 20;
/// Region sizes may go below the global floor: compact tab strips stay usable.
const REGION_FONT_SIZE_MIN: u32 = 10;
const ICON_SIZE_MIN: u32 = 14;
const ICON_SIZE_MAX: u32 = 32;

/// Column widths are stored unscaled; the frontend multiplies them by the font scale.
/// The lower bounds keep the header labels and the longest "[123,456 items]" readable.
const LIST_COL_MIN: u32 = 56;
const LIST_TIME_MIN: u32 = 84;
/// "123.4 GB / 465.7 GB" plus the usage bar needs more room than a plain file size.
const DRIVE_CAPACITY_MIN: u32 = 120;
const DRIVE_FREE_MIN: u32 = 56;
const LIST_COL_MAX: u32 = 480;
/// The name column holds full folder names, which can exceed the viewport width.
const NAME_COL_MAX: u32 = 4096;
/// The name column may be dragged narrower than a file name is long, but not past this.
const NAME_COL_MIN: u32 = 140;

/// A font family, not a stack: quotes, commas and separators would change the generated
/// CSS or let a hand-edited file break out of the property.
fn valid_font_family(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && !value
            .chars()
            .any(|c| c.is_control() || matches!(c, ';' | '{' | '}' | '"' | '\'' | ',' | '\\'))
}

fn sanitize_font_family(value: &str) -> String {
    let trimmed = value.trim();
    if valid_font_family(trimmed) {
        trimmed.to_string()
    } else {
        default_font_family()
    }
}

/// Region families may be empty, which means "inherit the UI font"; invalid input falls
/// back to inherit rather than silently switching to a different installed face.
fn sanitize_region_font_family(value: &str) -> String {
    let trimmed = value.trim();
    if valid_font_family(trimmed) {
        trimmed.to_string()
    } else {
        String::new()
    }
}

fn sanitize_font_size(value: u32) -> u32 {
    if (FONT_SIZE_MIN..=FONT_SIZE_MAX).contains(&value) {
        value
    } else {
        default_font_size()
    }
}

fn sanitize_region_font_size(value: u32, fallback: u32) -> u32 {
    if (REGION_FONT_SIZE_MIN..=FONT_SIZE_MAX).contains(&value) {
        value
    } else {
        fallback
    }
}

fn sanitize_icon_size(value: u32) -> u32 {
    if (ICON_SIZE_MIN..=ICON_SIZE_MAX).contains(&value) {
        value
    } else {
        default_icon_size()
    }
}

/// `0` keeps the fill-the-pane behaviour; a dragged width is clamped so the header label
/// and a few characters of the name stay readable.
fn sanitize_name_col(value: u32) -> u32 {
    if value == 0 {
        0
    } else {
        value.clamp(NAME_COL_MIN, NAME_COL_MAX)
    }
}

fn sanitize_list_col(value: u32, min: u32, fallback: u32) -> u32 {
    if (min..=LIST_COL_MAX).contains(&value) {
        value
    } else {
        fallback
    }
}

/// Accepts `#rgb` / `#rrggbb` (case-insensitive) and returns `#rrggbb`; anything else
/// becomes empty, meaning "no override".
fn sanitize_color(value: &str) -> String {
    let raw = value.trim().trim_start_matches('#');
    let expanded = if raw.len() == 3 {
        raw.chars().flat_map(|ch| [ch, ch]).collect::<String>()
    } else {
        raw.to_string()
    };
    if expanded.len() == 6 && expanded.chars().all(|ch| ch.is_ascii_hexdigit()) {
        format!("#{}", expanded.to_ascii_lowercase())
    } else {
        String::new()
    }
}

fn default_hotkey() -> String {
    "ctrl+alt+f".to_string()
}

fn default_dup_exclude() -> Vec<String> {
    [
        "node_modules",
        ".git",
        "$Recycle.Bin",
        "System Volume Information",
        "Windows",
        "Program Files",
        "Program Files (x86)",
    ]
    .iter()
    .map(|name| name.to_string())
    .collect()
}

/// Environment variables keep the defaults correct on systems where the drive layout or
/// user profile is not `C:`. They are expanded by `normalize()` before matching.
fn default_protect_block() -> Vec<String> {
    [
        "%SystemRoot%",
        "%ProgramFiles%",
        "%ProgramFiles(x86)%",
        "%ProgramData%",
        "%USERPROFILE%",
        "%USERPROFILE%\\AppData",
        "%APPDATA%",
        "%LOCALAPPDATA%",
    ]
    .iter()
    .map(|path| path.to_string())
    .collect()
}

fn default_protect_confirm() -> Vec<String> {
    Vec::new()
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            settings_version: SETTINGS_VERSION,
            language: default_language(),
            theme: default_theme(),
            preview_open: true,
            show_hidden: false,
            use_everything: true,
            sidebar_open: true,
            sidebar_width: 176,
            preview_width: 320,
            custom_places: Vec::new(),
            hidden_places: Vec::new(),
            external_preview: Vec::new(),
            color_rules: Vec::new(),
            shortcuts: Vec::new(),
            gpu_accel: true,
            reclaim_memory: false,
            update_interval_hours: 24,
            notify_ops: true,
            log_level: "info".to_string(),
            font_family: default_font_family(),
            font_size: default_font_size(),
            tab_font_family: String::new(),
            tab_font_size: default_tab_font_size(),
            list_font_family: String::new(),
            list_font_size: default_list_font_size(),
            nav_font_family: String::new(),
            nav_font_size: default_nav_font_size(),
            icon_size: default_icon_size(),
            icon_theme: "system".to_string(),
            list_name_width: default_list_name_width(),
            list_size_width: default_list_size_width(),
            list_time_width: default_list_time_width(),
            drive_capacity_width: default_drive_capacity_width(),
            drive_free_width: default_drive_free_width(),
            list_col_size: true,
            list_col_type: true,
            list_col_time: true,
            list_type_width: default_list_type_width(),
            undo_limit: 10,
            preview_max_file_mb: 64,
            preview_max_dimension: 4096,
            preview_text_kb: DEFAULT_PREVIEW_TEXT_KB,
            closed_tab_limit: 20,
            restore_tabs_on_start: true,
            new_tab_on_middle_click: true,
            dup_concurrency: 0,
            dup_max_mb_per_sec: 0,
            dup_exclude: default_dup_exclude(),
            protect_block: default_protect_block(),
            protect_confirm: default_protect_confirm(),
            webdav: Vec::new(),
            hotkey_enabled: false,
            global_hotkey: default_hotkey(),
            context_menu: false,
            associate_folders: false,
            autostart: false,
            autostart_minimized: true,
        }
    }
}

impl Settings {
    /// Repairs values that a hand-edited file or an older build may carry.
    pub fn normalize(mut self) -> Self {
        self.language = match self.language.as_str() {
            "en" => "en".to_string(),
            _ => "zh-CN".to_string(),
        };
        // Keep in sync with `src/themes.ts`; an unknown id falls back to the OS scheme.
        self.theme = match self.theme.as_str() {
            "light" => "light".to_string(),
            "sepia" => "sepia".to_string(),
            "mist" => "mist".to_string(),
            "light-green" => "light-green".to_string(),
            "dark" => "dark".to_string(),
            "midnight" => "midnight".to_string(),
            "graphite" => "graphite".to_string(),
            "nord" => "nord".to_string(),
            "forest" => "forest".to_string(),
            "dark-green" => "dark-green".to_string(),
            _ => "system".to_string(),
        };
        // The frontend enforces the same minimum; the upper bound only rejects absurd
        // hand-edited values that would push the panes off screen.
        self.sidebar_width = self.sidebar_width.clamp(140, 2000);
        self.preview_width = self.preview_width.clamp(220, 2000);
        self.update_interval_hours = match self.update_interval_hours {
            0 | 6 | 12 | 24 | 72 => self.update_interval_hours,
            _ => 24,
        };
        self.log_level = match self.log_level.as_str() {
            "error" | "warn" | "info" | "debug" => self.log_level,
            _ => "info".to_string(),
        };
        self.font_family = sanitize_font_family(&self.font_family);
        self.font_size = sanitize_font_size(self.font_size);
        self.tab_font_family = sanitize_region_font_family(&self.tab_font_family);
        self.tab_font_size = sanitize_region_font_size(self.tab_font_size, default_tab_font_size());
        self.list_font_family = sanitize_region_font_family(&self.list_font_family);
        self.list_font_size = sanitize_region_font_size(self.list_font_size, default_list_font_size());
        self.nav_font_family = sanitize_region_font_family(&self.nav_font_family);
        self.nav_font_size = sanitize_region_font_size(self.nav_font_size, default_nav_font_size());
        self.icon_size = sanitize_icon_size(self.icon_size);
        // Keep in sync with `src/iconThemes/catalog.ts`; an unknown id uses shell icons.
        self.icon_theme = match self.icon_theme.as_str() {
            "flat" | "material" | "catppuccin" => self.icon_theme,
            _ => "system".to_string(),
        };
        self.list_name_width = sanitize_name_col(self.list_name_width);
        self.list_size_width = sanitize_list_col(
            self.list_size_width,
            LIST_COL_MIN,
            default_list_size_width(),
        );
        self.list_time_width = sanitize_list_col(
            self.list_time_width,
            LIST_TIME_MIN,
            default_list_time_width(),
        );
        self.drive_capacity_width = sanitize_list_col(
            self.drive_capacity_width,
            DRIVE_CAPACITY_MIN,
            default_drive_capacity_width(),
        );
        self.drive_free_width =
            sanitize_list_col(self.drive_free_width, DRIVE_FREE_MIN, default_drive_free_width());
        self.list_type_width = sanitize_list_col(
            self.list_type_width,
            LIST_COL_MIN,
            default_list_type_width(),
        );
        self.undo_limit = self.undo_limit.clamp(1, 100);
        // Preview caps: the file cap also bounds what the fd:// handler will read, so the
        // upper bound keeps one accidental keystroke from reserving gigabytes.
        self.preview_max_file_mb = self.preview_max_file_mb.clamp(1, 4096);
        self.preview_max_dimension = self.preview_max_dimension.clamp(256, 16384);
        self.preview_text_kb = self.preview_text_kb.clamp(1, 4096);
        self.settings_version = SETTINGS_VERSION;
        self.closed_tab_limit = self.closed_tab_limit.clamp(1, 50);
        self.dup_concurrency = self.dup_concurrency.min(16);
        self.dup_max_mb_per_sec = self.dup_max_mb_per_sec.min(4096);
        self.dup_exclude.retain(|name| !name.trim().is_empty());
        self.protect_block = crate::protect::normalize_rules(&self.protect_block);
        self.protect_confirm = crate::protect::normalize_rules(&self.protect_confirm);
        self.color_rules.retain(|rule| !rule.pattern.trim().is_empty());
        self.color_rules.truncate(200);
        for rule in &mut self.color_rules {
            rule.pattern = rule.pattern.trim().to_string();
            if rule.pattern.chars().count() > 120 {
                rule.pattern = rule.pattern.chars().take(120).collect();
            }
            rule.foreground = sanitize_color(&rule.foreground);
            rule.background = sanitize_color(&rule.background);
        }
        self.webdav = normalize_webdav(std::mem::take(&mut self.webdav));
        self.global_hotkey = self.global_hotkey.trim().to_ascii_lowercase();
        if self.global_hotkey.is_empty() || self.global_hotkey.len() > 64 {
            self.global_hotkey = default_hotkey();
        }
        self
    }
}

/// Upper bound for the sidebar list; keeps a hand-edited file from turning the tree into
/// thousands of HTTP connections.
const MAX_WEBDAV: usize = 32;

/// Repairs connection entries and removes unusable ones. A URL is only required for a
/// connection to be kept; a missing name falls back to the URL so the sidebar still has a
/// label, and a missing id is derived from the name.
fn normalize_webdav(list: Vec<WebdavConnection>) -> Vec<WebdavConnection> {
    let mut out: Vec<WebdavConnection> = Vec::new();
    for mut conn in list.into_iter().take(MAX_WEBDAV) {
        conn.name = conn.name.trim().to_string();
        // Credentials are stored in Credential Manager and have their own fields. A URL
        // pasted with `user:password@host` must not persist the password in settings.toml
        // (or echo it back over `settings_load`). A string the parser cannot prove
        // credential-free is dropped with the connection: keeping it is a leak.
        conn.url = match crate::webdav::strip_userinfo(conn.url.trim().trim_end_matches('/')) {
            Some(url) => url,
            None => {
                // The URL itself may contain a password, so it is never logged. A literal
                // `@` in the first path segment has to be percent-encoded to pass this.
                log::warn!(
                    target: "flowdir::settings",
                    "WebDAV connection dropped: URL could not be proven credential-free"
                );
                String::new()
            }
        };
        conn.username = conn.username.trim().to_string();
        if conn.url.is_empty() {
            continue;
        }
        if conn.name.is_empty() {
            conn.name = conn.url.clone();
        }
        conn.id = sanitize_webdav_id(&conn.id);
        if conn.id.is_empty() {
            conn.id = sanitize_webdav_id(&conn.name);
        }
        if conn.id.is_empty() {
            conn.id = format!("dav-{}", out.len() + 1);
        }
        // Two connections sharing an id would make `webdav://id/…` ambiguous and overwrite
        // each other's stored password.
        let base = conn.id.clone();
        let mut suffix = 1;
        while out.iter().any(|existing| existing.id.eq_ignore_ascii_case(&conn.id)) {
            suffix += 1;
            conn.id = format!("{base}-{suffix}");
        }
        conn.root = normalize_webdav_root(&conn.root);
        out.push(conn);
    }
    out
}

/// Path-safe connection key: letters, digits, `_`, `-` and `.` survive; everything else is
/// replaced by `-`. Unicode letters are kept so a Chinese name remains readable.
fn sanitize_webdav_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.trim().chars() {
        if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.') {
            out.push(ch);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let id: String = out.trim_matches('-').chars().take(64).collect();
    // The id is also the WebDAV cache folder name; `.` and `..` would name the cache root
    // or its parent instead of a per-connection directory.
    if id.is_empty() || id.trim_matches('.').is_empty() {
        return String::new();
    }
    id
}

/// `\a\b\..\c` → `a/c`; leading and trailing separators are dropped.
fn normalize_webdav_root(raw: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let normalized = raw.replace('\\', "/");
    for part in normalized.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            parts.pop();
            continue;
        }
        parts.push(part);
    }
    parts.join("/")
}

const FILE: &str = "settings.toml";

/// Seed document for a fresh install. Comments written here survive later saves, which is
/// the whole reason this file is TOML and not JSON.
const TEMPLATE: &str = r#"# FlowDir 设置 / settings
# 改完立即生效，只有 gpu_accel 需要重启。 / Applies immediately; only gpu_accel needs a restart.

# 配置结构版本，请勿手动修改 / settings schema version, do not edit
settings_version = 1

# 界面语言 / UI language: "zh-CN" | "en"
language = "zh-CN"

# 主题 / theme: "system" | "light" | "sepia" | "mist" | "light-green" | "dark" | "midnight" | "graphite" | "nord" | "forest" | "dark-green"
theme = "system"

# 界面字体与字号（像素，12–20）/ UI font family and size in px
font_family = "Segoe UI Variable Text"
font_size = 13

# 标签页、文件列表、导航栏的字体（留空跟随界面字体）与字号（10–20）/ per-region font and size
tab_font_family = ""
tab_font_size = 12
list_font_family = ""
list_font_size = 13
nav_font_family = ""
nav_font_size = 12

# 图标大小（像素，14–32）/ icon size in px
icon_size = 20

# 文件与文件夹图标风格：system / flat / material / catppuccin
# file and folder icon style: system / flat / material / catppuccin
icon_theme = "system"

# 启动时展开预览面板 / show the preview panel on launch
preview_open = true

# 默认显示隐藏和系统项 / list hidden and system entries by default
show_hidden = false

# 搜索优先用 Everything（运行中才生效）/ prefer Everything while it is running
use_everything = true

# 显示左侧快速访问栏 / show the quick-access sidebar
sidebar_open = true

# 侧边栏和预览面板宽度（像素，可拖拽）/ sidebar and preview widths in px, drag-resizable
sidebar_width = 176
preview_width = 320

# 文件列表列显隐与“大小/类型/修改时间”列宽（像素，拖表头分隔线调整，双击恢复默认）
# file-list column visibility and column widths in px; drag a header divider, double-click to reset
list_col_size = true
list_col_type = true
list_col_time = true
# 名称列宽（像素，0 = 铺满可用宽度；拖表头右端分隔线调整）
# name column width in px; 0 fills the pane, drag the divider at the row's right edge
list_name_width = 0
list_size_width = 96
list_type_width = 88
list_time_width = 142

# 此电脑“容量/剩余”列宽（像素，可拖拽，双击恢复默认）
# drive overview capacity and free-space column widths in px; drag or double-click to reset
drive_capacity_width = 150
drive_free_width = 84

# WebView2 硬件合成，关闭省约 90MB 内存 / GPU compositing, saves ~90MB when off
gpu_accel = true

# 最小化时挂起 WebView2 回收内存（默认关闭，避免长期后台唤醒挂起）
# reclaim WebView2 memory on minimize; false by default to prevent resume hangs
reclaim_memory = false

# 自动检查更新间隔（小时，0 = 只在设置里手动检查）
# automatic update check interval in hours; 0 = manual checks only
update_interval_hours = 24

# 长任务在后台完成时发系统通知 / system notification when a long operation finishes
notify_ops = true

# 诊断日志级别 / diagnostic log level: "error" | "warn" | "info" | "debug"
log_level = "info"

# 额外的快速访问项 / extra quick-access entries
# custom_places = [{ name = "项目", path = 'D:\Codes' }]
custom_places = []

# 已删除的内置快速访问项 / removed built-ins: home | desktop | downloads | documents
hidden_places = []

# 外部预览程序：为内置预览不支持的扩展名指定程序，{path} 会替换为文件路径，
# 省略 {path} 时自动追加到命令末尾 / external preview per extension; {path} is
# replaced with the file path, or appended when missing
# external_preview = [{ ext = "docx", command = '"C:\Program Files\Microsoft Office\root\Office16\WINWORD.EXE" "{path}"' }]
external_preview = []

# 颜色/高亮规则：按文件名通配符（* ?）或包含匹配，可改文字色与背景色；folders 控制是否作用于文件夹
# color/highlight rules: name glob (* ?) or substring, optional text and background colors;
# folders = true also paints matching directories
# color_rules = [{ pattern = "*.ps1", foreground = '#2563eb', background = '', folders = false }]
color_rules = []

# 快捷键覆盖（只记录改过的项，默认值内置）/ shortcut overrides, defaults live in the app
# shortcuts = [{ id = "search", keys = "ctrl+shift+f" }]
shortcuts = []

# 撤销/重做历史深度（1–100）/ undo and redo history depth, 1–100
undo_limit = 10

# 预览上限：最大文件（MB，1–4096）、最大渲染边长（像素，256–16384）、文本预览长度（KB，1–4096）
# preview caps: largest file in MB, largest rendered edge in px, text preview size in KB
preview_max_file_mb = 64
preview_max_dimension = 4096
preview_text_kb = 256

# 可恢复的已关闭标签数量（1–50）/ closed tabs remembered for Ctrl+Shift+T, 1–50
closed_tab_limit = 20

# 启动时恢复上次的标签 / restore the previous tabs on launch
restore_tabs_on_start = true

# 中键或 Ctrl+点击文件夹时在后台新标签打开；关闭则改为当前标签
# middle-click or Ctrl+click a folder opens a background tab; off = reuse the current tab
new_tab_on_middle_click = true

# 重复文件扫描的并发线程（0 = min(4, 逻辑核心/2)，最大 16）
# duplicate-scan worker threads; 0 picks min(4, logical cores / 2), capped at 16
dup_concurrency = 0

# 重复文件扫描的读取限速（MB/s，0 = 不限）/ duplicate-scan read limit in MB/s, 0 = unlimited
dup_max_mb_per_sec = 0

# 重复文件扫描跳过的目录名 / directory names the duplicate scan skips
dup_exclude = [
  "node_modules",
  ".git",
  "$Recycle.Bin",
  "System Volume Information",
  "Windows",
  "Program Files",
  "Program Files (x86)",
]

# 文件保护：删除、移动或重命名这些路径（及其上级目录）会被直接拒绝
# file protection: delete/move/rename on these paths or their ancestors is refused
# 支持 %VAR% 环境变量；驱动器根目录始终受保护 / supports %VAR%; volume roots are always protected
protect_block = [
  "%SystemRoot%",
  "%ProgramFiles%",
  "%ProgramFiles(x86)%",
  "%ProgramData%",
  "%USERPROFILE%",
  "%USERPROFILE%\\AppData",
  "%APPDATA%",
  "%LOCALAPPDATA%",
]

# 文件保护：这些路径允许操作，但必须先输入指定文字确认
# file protection: these paths require a typed confirmation before the operation starts
protect_confirm = []

# 系统集成（全部写入 HKCU，可随时关闭；dev 构建使用独立命名空间）
# system integration; every entry is user-level and reversible, dev builds use
# their own key namespace
# 全局热键开关与组合（至少一个 Ctrl/Alt/Shift）/ global hotkey switch and combination
hotkey_enabled = false
global_hotkey = "ctrl+alt+f"

# 资源管理器右键菜单「用 FlowDir 打开」/ Explorer context menu entry
context_menu = false

# 在「打开方式」中提供文件夹和驱动器，不接管系统默认 / add folders and drives to
# "Open with"; never claims the default verb
associate_folders = false

# 开机自启（HKCU Run）与启动时隐藏到托盘 / autostart and start minimized to the tray
autostart = false
autostart_minimized = true
"#;

/// On-disk shape: snake_case keys, no coupling to the camelCase IPC payload.
#[derive(Deserialize)]
#[serde(default)]
struct FileSettings {
    settings_version: u32,
    language: String,
    theme: String,
    preview_open: bool,
    show_hidden: bool,
    use_everything: bool,
    sidebar_open: bool,
    sidebar_width: u32,
    preview_width: u32,
    gpu_accel: bool,
    reclaim_memory: bool,
    update_interval_hours: u32,
    notify_ops: bool,
    log_level: String,
    font_family: String,
    font_size: u32,
    tab_font_family: String,
    tab_font_size: u32,
    list_font_family: String,
    list_font_size: u32,
    nav_font_family: String,
    nav_font_size: u32,
    icon_size: u32,
    icon_theme: String,
    list_name_width: u32,
    list_size_width: u32,
    list_time_width: u32,
    drive_capacity_width: u32,
    drive_free_width: u32,
    list_col_size: bool,
    list_col_type: bool,
    list_col_time: bool,
    list_type_width: u32,
    custom_places: Vec<QuickPlace>,
    hidden_places: Vec<String>,
    external_preview: Vec<ExternalPreview>,
    color_rules: Vec<ColorRule>,
    shortcuts: Vec<ShortcutOverride>,
    undo_limit: u32,
    preview_max_file_mb: u32,
    preview_max_dimension: u32,
    preview_text_kb: u32,
    closed_tab_limit: u32,
    restore_tabs_on_start: bool,
    new_tab_on_middle_click: bool,
    dup_concurrency: u32,
    dup_max_mb_per_sec: u32,
    dup_exclude: Vec<String>,
    #[serde(default = "default_protect_block")]
    protect_block: Vec<String>,
    #[serde(default = "default_protect_confirm")]
    protect_confirm: Vec<String>,
    /// Passwords are not part of this shape; they live in Credential Manager.
    webdav: Vec<WebdavConnection>,
    hotkey_enabled: bool,
    global_hotkey: String,
    context_menu: bool,
    associate_folders: bool,
    autostart: bool,
    autostart_minimized: bool,
}

impl Default for FileSettings {
    fn default() -> Self {
        let base = Settings::default();
        Self {
            // 0 = the file predates the schema marker; `From<FileSettings>` migrates it.
            settings_version: 0,
            language: base.language,
            theme: base.theme,
            preview_open: base.preview_open,
            show_hidden: base.show_hidden,
            use_everything: base.use_everything,
            sidebar_open: base.sidebar_open,
            sidebar_width: base.sidebar_width,
            preview_width: base.preview_width,
            gpu_accel: base.gpu_accel,
            reclaim_memory: base.reclaim_memory,
            update_interval_hours: base.update_interval_hours,
            notify_ops: base.notify_ops,
            log_level: base.log_level,
            font_family: base.font_family,
            font_size: base.font_size,
            tab_font_family: base.tab_font_family,
            tab_font_size: base.tab_font_size,
            list_font_family: base.list_font_family,
            list_font_size: base.list_font_size,
            nav_font_family: base.nav_font_family,
            nav_font_size: base.nav_font_size,
            icon_size: base.icon_size,
            icon_theme: base.icon_theme,
            list_name_width: base.list_name_width,
            list_size_width: base.list_size_width,
            list_time_width: base.list_time_width,
            drive_capacity_width: base.drive_capacity_width,
            drive_free_width: base.drive_free_width,
            list_col_size: base.list_col_size,
            list_col_type: base.list_col_type,
            list_col_time: base.list_col_time,
            list_type_width: base.list_type_width,
            custom_places: base.custom_places,
            hidden_places: base.hidden_places,
            external_preview: base.external_preview,
            color_rules: base.color_rules,
            shortcuts: base.shortcuts,
            undo_limit: base.undo_limit,
            preview_max_file_mb: base.preview_max_file_mb,
            preview_max_dimension: base.preview_max_dimension,
            preview_text_kb: base.preview_text_kb,
            closed_tab_limit: base.closed_tab_limit,
            restore_tabs_on_start: base.restore_tabs_on_start,
            new_tab_on_middle_click: base.new_tab_on_middle_click,
            dup_concurrency: base.dup_concurrency,
            dup_max_mb_per_sec: base.dup_max_mb_per_sec,
            dup_exclude: base.dup_exclude,
            protect_block: base.protect_block,
            protect_confirm: base.protect_confirm,
            webdav: base.webdav,
            hotkey_enabled: base.hotkey_enabled,
            global_hotkey: base.global_hotkey,
            context_menu: base.context_menu,
            associate_folders: base.associate_folders,
            autostart: base.autostart,
            autostart_minimized: base.autostart_minimized,
        }
    }
}

impl From<FileSettings> for Settings {
    fn from(file: FileSettings) -> Self {
        // Version 0 files predate the schema marker. Only the old 8 KB default is
        // migrated, so a deliberately chosen value (including a different small one)
        // survives; `normalize` stamps the current version afterwards.
        let preview_text_kb =
            if file.settings_version < SETTINGS_VERSION && file.preview_text_kb == LEGACY_PREVIEW_TEXT_KB {
                DEFAULT_PREVIEW_TEXT_KB
            } else {
                file.preview_text_kb
            };
        Self {
            settings_version: file.settings_version,
            language: file.language,
            theme: file.theme,
            preview_open: file.preview_open,
            show_hidden: file.show_hidden,
            use_everything: file.use_everything,
            sidebar_open: file.sidebar_open,
            sidebar_width: file.sidebar_width,
            preview_width: file.preview_width,
            gpu_accel: file.gpu_accel,
            reclaim_memory: file.reclaim_memory,
            update_interval_hours: file.update_interval_hours,
            notify_ops: file.notify_ops,
            log_level: file.log_level,
            font_family: file.font_family,
            font_size: file.font_size,
            tab_font_family: file.tab_font_family,
            tab_font_size: file.tab_font_size,
            list_font_family: file.list_font_family,
            list_font_size: file.list_font_size,
            nav_font_family: file.nav_font_family,
            nav_font_size: file.nav_font_size,
            icon_size: file.icon_size,
            icon_theme: file.icon_theme,
            list_name_width: file.list_name_width,
            list_size_width: file.list_size_width,
            list_time_width: file.list_time_width,
            drive_capacity_width: file.drive_capacity_width,
            drive_free_width: file.drive_free_width,
            list_col_size: file.list_col_size,
            list_col_type: file.list_col_type,
            list_col_time: file.list_col_time,
            list_type_width: file.list_type_width,
            custom_places: file.custom_places,
            hidden_places: file.hidden_places,
            external_preview: file.external_preview,
            color_rules: file.color_rules,
            shortcuts: file.shortcuts,
            undo_limit: file.undo_limit,
            preview_max_file_mb: file.preview_max_file_mb,
            preview_max_dimension: file.preview_max_dimension,
            preview_text_kb,
            closed_tab_limit: file.closed_tab_limit,
            restore_tabs_on_start: file.restore_tabs_on_start,
            new_tab_on_middle_click: file.new_tab_on_middle_click,
            dup_concurrency: file.dup_concurrency,
            dup_max_mb_per_sec: file.dup_max_mb_per_sec,
            dup_exclude: file.dup_exclude,
            protect_block: file.protect_block,
            protect_confirm: file.protect_confirm,
            webdav: file.webdav,
            hotkey_enabled: file.hotkey_enabled,
            global_hotkey: file.global_hotkey,
            context_menu: file.context_menu,
            associate_folders: file.associate_folders,
            autostart: file.autostart,
            autostart_minimized: file.autostart_minimized,
        }
    }
}

pub fn load<R: Runtime>(app: &AppHandle<R>) -> Settings {
    load_impl(app, true)
}

/// Same read as [`load`], but a transient failure does not latch [`load_failed`].
///
/// Background readers (the periodic update check) must not be able to turn one momentary
/// sharing violation into a session-wide save lock: the startup load is the only caller
/// whose failure means "the in-memory settings may not match the file".
pub fn load_unlatched<R: Runtime>(app: &AppHandle<R>) -> Settings {
    load_impl(app, false)
}

fn load_impl<R: Runtime>(app: &AppHandle<R>, latch: bool) -> Settings {
    let Ok(dir) = store::config_dir(app) else {
        return Settings::default();
    };
    let path = dir.join(FILE);
    // `settings.toml` → `settings.toml.bak` → defaults. `store::write_atomic` keeps the
    // previous file under `<name>.bak`. A parse failure never writes: overwriting a
    // hand-edited file with the template loses the user's settings for good.
    //
    // A *read* failure is different from both: the content may be perfectly fine and only
    // momentarily inaccessible (another process holding it, a scanner, a disconnected
    // profile). Defaults are returned for this run, but nothing is written, so the next
    // launch reads the real file again.
    let mut unreadable = false;
    match read_settings(&path) {
        Parse::Ok(settings) => return *settings,
        Parse::Invalid => {
            CONFIG_REJECTED.store(true, Ordering::Relaxed);
            let _ = std::fs::copy(&path, dir.join("settings.rejected.toml"));
        }
        Parse::Failed => unreadable = true,
        Parse::Missing => {}
    }
    match parse_file(&dir.join("settings.toml.bak")) {
        Parse::Ok(settings) => {
            // The primary file exists but could not be read, so the backup is a stale
            // snapshot. It is the best available config for this run, but the load still
            // counts as failed: setup must not apply integration switches from it, and the
            // UI must not mistake it for the file the user last saved.
            if unreadable && latch {
                LOAD_FAILED.store(true, Ordering::Relaxed);
            }
            return *settings;
        }
        Parse::Failed => unreadable = true,
        _ => {}
    }
    // One-time conversion from the JSON file used before TOML support. Skipped while the
    // TOML file is unreadable: `save` would rewrite a file we could not open.
    let legacy = dir.join("settings.json");
    if !unreadable {
        if let Ok(bytes) = std::fs::read(&legacy) {
            if let Ok(settings) = serde_json::from_slice::<Settings>(&bytes) {
                let settings = settings.normalize();
                if save(app, &settings).is_ok() {
                    let _ = std::fs::remove_file(&legacy);
                }
                return settings;
            }
        }
    }
    let defaults = Settings::default().normalize();
    if unreadable {
        if latch {
            LOAD_FAILED.store(true, Ordering::Relaxed);
        }
    } else if !path.exists() {
        // Materialize the commented template only when there is nothing to protect.
        let _ = save(app, &defaults);
    }
    defaults
}

enum Parse {
    Ok(Box<Settings>),
    Invalid,
    Missing,
    /// The file exists (or access was denied) but could not be read.
    Failed,
}

/// Retries a transient read failure before giving up: settings are read once at startup,
/// when a backup agent or antivirus is the most likely momentary holder of the file.
fn read_settings(path: &std::path::Path) -> Parse {
    const RETRIES: usize = 3;
    const RETRY_DELAY: Duration = Duration::from_millis(40);
    let mut parsed = parse_file(path);
    for _ in 0..RETRIES {
        if !matches!(parsed, Parse::Failed) {
            break;
        }
        std::thread::sleep(RETRY_DELAY);
        parsed = parse_file(path);
    }
    parsed
}

fn parse_file(path: &std::path::Path) -> Parse {
    match std::fs::read_to_string(path) {
        Ok(text) => match toml_edit::de::from_str::<FileSettings>(&text) {
            Ok(file) => Parse::Ok(Box::new(Settings::from(file).normalize())),
            Err(_) => Parse::Invalid,
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Parse::Missing,
        Err(_) => Parse::Failed,
    }
}

/// Serializes the whole read-modify-write window of `save`: `write_atomic` only
/// serializes the final rename, and two concurrent saves would each patch their own
/// stale snapshot, silently dropping the other's fields.
static SAVE_LOCK: Mutex<()> = Mutex::new(());

pub fn save<R: Runtime>(app: &AppHandle<R>, settings: &Settings) -> Result<(), ApiError> {
    let _guard = SAVE_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
    let dir = store::config_dir(app)?;
    std::fs::create_dir_all(&dir).map_err(|e| ApiError::new("CONFIG_DIR", e.to_string()))?;
    let path = dir.join(FILE);
    // Only a missing file starts from the template. Falling back on *any* read error would
    // write the template over a file that merely could not be opened, wiping real settings.
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => TEMPLATE.to_string(),
        Err(err) => {
            return Err(ApiError::new(
                "CONFIG_READ",
                format!("{}: {err}", path.display()),
            ));
        }
    };
    let mut doc = match text.parse::<DocumentMut>() {
        Ok(doc) => doc,
        Err(_) => {
            // An explicit save may legitimately repair a broken file, but the broken
            // content is still kept aside instead of being silently replaced.
            let _ = std::fs::copy(&path, dir.join("settings.rejected.toml"));
            TEMPLATE.parse().expect("template parses")
        }
    };

    set_value(
        &mut doc,
        "settings_version",
        Value::from(settings.settings_version as i64),
    );
    set_value(&mut doc, "language", Value::from(settings.language.as_str()));
    set_value(&mut doc, "theme", Value::from(settings.theme.as_str()));
    set_value(&mut doc, "preview_open", Value::from(settings.preview_open));
    set_value(&mut doc, "show_hidden", Value::from(settings.show_hidden));
    set_value(&mut doc, "use_everything", Value::from(settings.use_everything));
    set_value(&mut doc, "sidebar_open", Value::from(settings.sidebar_open));
    set_value(&mut doc, "sidebar_width", Value::from(settings.sidebar_width as i64));
    set_value(&mut doc, "preview_width", Value::from(settings.preview_width as i64));
    set_value(&mut doc, "gpu_accel", Value::from(settings.gpu_accel));
    set_value(&mut doc, "reclaim_memory", Value::from(settings.reclaim_memory));
    set_value(
        &mut doc,
        "update_interval_hours",
        Value::from(settings.update_interval_hours as i64),
    );
    set_value(&mut doc, "notify_ops", Value::from(settings.notify_ops));
    set_value(&mut doc, "log_level", Value::from(settings.log_level.as_str()));
    set_value(&mut doc, "font_family", Value::from(settings.font_family.as_str()));
    set_value(&mut doc, "font_size", Value::from(settings.font_size as i64));
    set_value(&mut doc, "tab_font_family", Value::from(settings.tab_font_family.as_str()));
    set_value(&mut doc, "tab_font_size", Value::from(settings.tab_font_size as i64));
    set_value(&mut doc, "list_font_family", Value::from(settings.list_font_family.as_str()));
    set_value(&mut doc, "list_font_size", Value::from(settings.list_font_size as i64));
    set_value(&mut doc, "nav_font_family", Value::from(settings.nav_font_family.as_str()));
    set_value(&mut doc, "nav_font_size", Value::from(settings.nav_font_size as i64));
    set_value(&mut doc, "icon_size", Value::from(settings.icon_size as i64));
    set_value(&mut doc, "icon_theme", Value::from(settings.icon_theme.as_str()));
    set_value(
        &mut doc,
        "list_size_width",
        Value::from(settings.list_size_width as i64),
    );
    set_value(
        &mut doc,
        "list_time_width",
        Value::from(settings.list_time_width as i64),
    );
    set_value(
        &mut doc,
        "list_name_width",
        Value::from(settings.list_name_width as i64),
    );
    set_value(
        &mut doc,
        "drive_capacity_width",
        Value::from(settings.drive_capacity_width as i64),
    );
    set_value(
        &mut doc,
        "drive_free_width",
        Value::from(settings.drive_free_width as i64),
    );
    set_value(&mut doc, "list_col_size", Value::from(settings.list_col_size));
    set_value(&mut doc, "list_col_type", Value::from(settings.list_col_type));
    set_value(&mut doc, "list_col_time", Value::from(settings.list_col_time));
    set_value(
        &mut doc,
        "list_type_width",
        Value::from(settings.list_type_width as i64),
    );
    set_value(&mut doc, "undo_limit", Value::from(settings.undo_limit as i64));
    set_value(
        &mut doc,
        "preview_max_file_mb",
        Value::from(settings.preview_max_file_mb as i64),
    );
    set_value(
        &mut doc,
        "preview_max_dimension",
        Value::from(settings.preview_max_dimension as i64),
    );
    set_value(
        &mut doc,
        "preview_text_kb",
        Value::from(settings.preview_text_kb as i64),
    );
    set_value(
        &mut doc,
        "closed_tab_limit",
        Value::from(settings.closed_tab_limit as i64),
    );
    set_value(
        &mut doc,
        "restore_tabs_on_start",
        Value::from(settings.restore_tabs_on_start),
    );
    set_value(
        &mut doc,
        "new_tab_on_middle_click",
        Value::from(settings.new_tab_on_middle_click),
    );
    set_value(
        &mut doc,
        "dup_concurrency",
        Value::from(settings.dup_concurrency as i64),
    );
    set_value(
        &mut doc,
        "dup_max_mb_per_sec",
        Value::from(settings.dup_max_mb_per_sec as i64),
    );
    set_value(
        &mut doc,
        "hotkey_enabled",
        Value::from(settings.hotkey_enabled),
    );
    set_value(
        &mut doc,
        "global_hotkey",
        Value::from(settings.global_hotkey.as_str()),
    );
    // Connection entries are inline tables for the same reason as `custom_places`: they keep
    // their position in the document, so the comments around them survive a rewrite.
    let mut webdav = toml_edit::Array::new();
    for conn in &settings.webdav {
        let mut entry = toml_edit::InlineTable::new();
        entry.insert("id", Value::from(conn.id.as_str()));
        entry.insert("name", Value::from(conn.name.as_str()));
        entry.insert("url", Value::from(conn.url.as_str()));
        entry.insert("username", Value::from(conn.username.as_str()));
        entry.insert("root", Value::from(conn.root.as_str()));
        entry.insert("insecure_tls", Value::from(conn.insecure_tls));
        webdav.push(Value::InlineTable(entry));
    }
    set_value(&mut doc, "webdav", Value::Array(webdav));

    set_value(&mut doc, "context_menu", Value::from(settings.context_menu));
    set_value(
        &mut doc,
        "associate_folders",
        Value::from(settings.associate_folders),
    );
    set_value(&mut doc, "autostart", Value::from(settings.autostart));
    set_value(
        &mut doc,
        "autostart_minimized",
        Value::from(settings.autostart_minimized),
    );

    let mut exclude = toml_edit::Array::new();
    for name in &settings.dup_exclude {
        exclude.push(name.as_str());
    }
    set_value(&mut doc, "dup_exclude", Value::Array(exclude));

    for (key, list) in [
        ("protect_block", &settings.protect_block),
        ("protect_confirm", &settings.protect_confirm),
    ] {
        let mut paths = toml_edit::Array::new();
        for path in list {
            paths.push(path.as_str());
        }
        set_value(&mut doc, key, Value::Array(paths));
    }

    let mut hidden = toml_edit::Array::new();
    for key in &settings.hidden_places {
        hidden.push(key.as_str());
    }
    set_value(&mut doc, "hidden_places", Value::Array(hidden));

    let mut external = toml_edit::Array::new();
    for rule in &settings.external_preview {
        let mut entry = toml_edit::InlineTable::new();
        entry.insert("ext", Value::from(rule.ext.as_str()));
        entry.insert("command", Value::from(rule.command.as_str()));
        external.push(Value::InlineTable(entry));
    }
    set_value(&mut doc, "external_preview", Value::Array(external));

    let mut colors = toml_edit::Array::new();
    for rule in &settings.color_rules {
        let mut entry = toml_edit::InlineTable::new();
        entry.insert("pattern", Value::from(rule.pattern.as_str()));
        entry.insert("foreground", Value::from(rule.foreground.as_str()));
        entry.insert("background", Value::from(rule.background.as_str()));
        entry.insert("folders", Value::from(rule.folders));
        colors.push(Value::InlineTable(entry));
    }
    set_value(&mut doc, "color_rules", Value::Array(colors));

    let mut shortcuts = toml_edit::Array::new();
    for shortcut in &settings.shortcuts {
        let mut entry = toml_edit::InlineTable::new();
        entry.insert("id", Value::from(shortcut.id.as_str()));
        entry.insert("keys", Value::from(shortcut.keys.as_str()));
        shortcuts.push(Value::InlineTable(entry));
    }
    set_value(&mut doc, "shortcuts", Value::Array(shortcuts));

    // Written as an inline array, not `[[custom_places]]`: array-of-tables entries have no
    // stable position in the document, so rewriting them would drag the key to the end and
    // strand the comments that documented it. Reading still accepts both forms.
    let mut places = toml_edit::Array::new();
    for place in &settings.custom_places {
        let mut entry = toml_edit::InlineTable::new();
        entry.insert("name", Value::from(place.name.as_str()));
        entry.insert("path", Value::from(place.path.as_str()));
        places.push(Value::InlineTable(entry));
    }
    set_value(&mut doc, "custom_places", Value::Array(places));

    store::write_atomic(&path, doc.to_string().as_bytes())
        .map_err(|e| ApiError::new("IO", e.to_string()))
}

/// Replaces a key's value but keeps the surrounding decoration, so comments above the key
/// and inline trailing comments survive every save.
fn set_value(doc: &mut DocumentMut, key: &str, value: Value) {
    let table = doc.as_table_mut();
    let was_table_array = matches!(table.get(key), Some(Item::ArrayOfTables(_)));
    match table.get_mut(key) {
        Some(item) => {
            let decor = item.as_value().map(|old| old.decor().clone());
            *item = Item::Value(value);
            if let Some(new) = item.as_value_mut() {
                let mut kept = decor.unwrap_or_default();
                // Values created in code carry no leading space; keep `key = value` spacing
                // even when the previous item was an array-of-tables with no value decor.
                if kept.prefix().is_none() {
                    kept.set_prefix(" ");
                }
                *new.decor_mut() = kept;
            }
        }
        None => {
            table.insert(key, Item::Value(value));
        }
    }
    // An `[[key]]` header has no `key = value` spacing; restore it when the entry becomes a
    // plain value, otherwise the line renders as `key= []`.
    if was_table_array {
        if let Some(mut k) = doc.as_table_mut().key_mut(key) {
            k.leaf_decor_mut().set_suffix(" ");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_rule_patterns_are_truncated_on_a_char_boundary() {
        // 120 ASCII bytes followed by a multi-byte character used to make `String::truncate`
        // panic on a save or on startup.
        let mut settings = Settings::default();
        settings.color_rules.push(ColorRule {
            pattern: format!("{}汉", "a".repeat(120)),
            foreground: String::new(),
            background: String::new(),
            folders: false,
        });
        let normalized = settings.normalize();
        assert_eq!(normalized.color_rules[0].pattern.chars().count(), 120);
    }

    #[test]
    fn invalid_font_values_fall_back() {
        let parsed = Settings {
            font_family: "  Segoe UI  ".to_string(),
            font_size: 18,
            ..Settings::default()
        }
        .normalize();
        assert_eq!(parsed.font_family, "Segoe UI");
        assert_eq!(parsed.font_size, 18);

        for bad in ["", "Bad; color: red", "\"Arial\", serif", "Arial}"] {
            let parsed = Settings {
                font_family: bad.to_string(),
                ..Settings::default()
            }
            .normalize();
            assert_eq!(parsed.font_family, "Segoe UI Variable Text", "{bad}");
        }

        for bad in [0, 11, 21, u32::MAX] {
            let parsed = Settings {
                font_size: bad,
                ..Settings::default()
            }
            .normalize();
            assert_eq!(parsed.font_size, 13, "{bad}");
        }
    }

    /// Hand-edited values outside the UI's ranges must not leak into the layout/updater.
    #[test]
    fn invalid_general_values_normalize() {
        let parsed = Settings {
            language: "fr".into(),
            theme: "purple".into(),
            icon_theme: "emoji".into(),
            sidebar_width: 0,
            preview_width: 99_999,
            update_interval_hours: 48,
            ..Settings::default()
        }
        .normalize();
        assert_eq!(parsed.language, "zh-CN");
        assert_eq!(parsed.theme, "system");
        assert_eq!(parsed.icon_theme, "system");
        assert_eq!(parsed.sidebar_width, 140);
        assert_eq!(parsed.preview_width, 2000);
        assert_eq!(parsed.update_interval_hours, 24);

        let kept = Settings {
            language: "en".into(),
            theme: "dark".into(),
            sidebar_width: 300,
            preview_width: 480,
            update_interval_hours: 0,
            ..Settings::default()
        }
        .normalize();
        assert_eq!(kept.language, "en");
        assert_eq!(kept.theme, "dark");
        assert_eq!(kept.sidebar_width, 300);
        assert_eq!(kept.preview_width, 480);
        assert_eq!(kept.update_interval_hours, 0);
    }

    #[test]
    fn region_fonts_normalize() {        let parsed = Settings {
            tab_font_family: "  Consolas  ".to_string(),
            tab_font_size: 11,
            list_font_family: "".to_string(),
            list_font_size: 18,
            nav_font_family: "Bad; color: red".to_string(),
            nav_font_size: 9,
            ..Settings::default()
        }
        .normalize();
        assert_eq!(parsed.tab_font_family, "Consolas");
        assert_eq!(parsed.tab_font_size, 11);
        assert_eq!(parsed.list_font_family, "");
        assert_eq!(parsed.list_font_size, 18);
        // Invalid families and out-of-range sizes fall back to inherit/defaults.
        assert_eq!(parsed.nav_font_family, "");
        assert_eq!(parsed.nav_font_size, 12);

        for bad in [0, 9, 21, u32::MAX] {
            let parsed = Settings {
                tab_font_size: bad,
                ..Settings::default()
            }
            .normalize();
            assert_eq!(parsed.tab_font_size, 12, "{bad}");
        }
    }

    #[test]
    fn list_column_widths_fall_back() {
        let parsed = Settings {
            list_size_width: 56,
            list_time_width: 480,
            drive_capacity_width: 120,
            drive_free_width: 480,
            ..Settings::default()
        }
        .normalize();
        assert_eq!(parsed.list_size_width, 56);
        assert_eq!(parsed.list_time_width, 480);
        assert_eq!(parsed.drive_capacity_width, 120);
        assert_eq!(parsed.drive_free_width, 480);

        for bad in [0, 119, 481, u32::MAX] {
            let parsed = Settings {
                drive_capacity_width: bad,
                ..Settings::default()
            }
            .normalize();
            assert_eq!(parsed.drive_capacity_width, 150, "{bad}");
        }

        for bad in [0, 55, 481, u32::MAX] {
            let parsed = Settings {
                drive_free_width: bad,
                ..Settings::default()
            }
            .normalize();
            assert_eq!(parsed.drive_free_width, 84, "{bad}");
        }

        for bad in [0, 55, 481, u32::MAX] {
            let parsed = Settings {
                list_size_width: bad,
                ..Settings::default()
            }
            .normalize();
            assert_eq!(parsed.list_size_width, 96, "{bad}");
        }

        for bad in [0, 83, 481, u32::MAX] {
            let parsed = Settings {
                list_time_width: bad,
                ..Settings::default()
            }
            .normalize();
            assert_eq!(parsed.list_time_width, 142, "{bad}");
        }
    }

    #[test]
    fn name_column_width_fills_by_default_and_clamps() {
        assert_eq!(Settings::default().list_name_width, 0);
        let legacy: FileSettings = toml_edit::de::from_str("language = \"en\"").unwrap();
        assert_eq!(legacy.list_name_width, 0);
        let parsed: FileSettings = toml_edit::de::from_str("list_name_width = 260").unwrap();
        assert_eq!(Settings::from(parsed).normalize().list_name_width, 260);
        for (bad, want) in [(1u32, 140u32), (139, 140), (481, 481), (4097, 4096), (u32::MAX, 4096)] {
            let got = Settings {
                list_name_width: bad,
                ..Settings::default()
            }
            .normalize()
            .list_name_width;
            assert_eq!(got, want, "{bad}");
        }
    }

    #[test]
    fn webdav_connections_survive_a_file_round_trip() {
        // `settings.toml` is snake_case while the IPC payload is camelCase; the alias on
        // `insecure_tls` is what keeps both readable from the same struct.
        let text = r#"
webdav = [{ id = "nas", name = "NAS", url = "https://nas.example/dav", username = "me", root = "photos", insecure_tls = true }]
"#;
        let parsed: FileSettings = toml_edit::de::from_str(text).unwrap();
        let settings = Settings::from(parsed).normalize();
        assert_eq!(settings.webdav.len(), 1);
        assert_eq!(settings.webdav[0].id, "nas");
        assert_eq!(settings.webdav[0].root, "photos");
        assert!(settings.webdav[0].insecure_tls);
    }

    #[test]
    fn webdav_urls_never_keep_userinfo() {
        let strip = crate::webdav::strip_userinfo;
        assert_eq!(
            strip("https://alice:pass@nas.example/dav"),
            Some("https://nas.example/dav".to_string())
        );
        assert_eq!(
            strip("https://nas.example/dav"),
            Some("https://nas.example/dav".to_string())
        );
        // A password may itself contain `@`; the last one separates the userinfo.
        assert_eq!(
            strip("https://alice:p@ss@nas.example/dav"),
            Some("https://nas.example/dav".to_string())
        );
        // `/`, `?` and `#` end the authority, so a password containing one looks like
        // `user:pa`; the old code echoed the original string (and persisted the secret).
        assert_eq!(strip("https://alice:pa/ss@nas.example/dav"), None);
        assert_eq!(strip("https://alice:pa?ss@nas.example/dav"), None);
        assert_eq!(strip("https://alice:pa#ss@nas.example/dav"), None);
        // `user:123/ss@host` is the numeric variant: the "port" is ambiguous, so an `@`
        // in the first path segment still marks it unsafe.
        assert_eq!(strip("https://alice:123/ss@nas.example/dav"), None);
        let normalized = Settings {
            webdav: vec![WebdavConnection {
                id: "nas".into(),
                name: "NAS".into(),
                url: "https://alice:pass@nas.example/dav/".into(),
                username: "alice".into(),
                root: String::new(),
                insecure_tls: false,
            }],
            ..Settings::default()
        }
        .normalize();
        assert_eq!(normalized.webdav[0].url, "https://nas.example/dav");
    }

    #[test]
    fn webdav_ids_are_repaired_and_deduplicated() {
        let settings = Settings {
            webdav: vec![
                WebdavConnection {
                    id: "家用 NAS".into(),
                    name: "家用 NAS".into(),
                    url: "https://a.example/dav/".into(),
                    ..Default::default()
                },
                WebdavConnection {
                    id: "".into(),
                    name: "家用 NAS".into(),
                    url: "https://b.example/dav".into(),
                    ..Default::default()
                },
                WebdavConnection {
                    id: "ignored".into(),
                    name: "no url".into(),
                    ..Default::default()
                },
            ],
            ..Settings::default()
        }
        .normalize();
        // The entry without a URL is dropped; the second copy of the derived id gets a suffix.
        assert_eq!(settings.webdav.len(), 2);
        assert_eq!(settings.webdav[0].id, "家用-NAS");
        assert_ne!(settings.webdav[0].id, settings.webdav[1].id);
        assert_eq!(settings.webdav[0].url, "https://a.example/dav");
    }

    #[test]
    fn webdav_ids_cannot_become_dot_segments() {
        let settings = Settings {
            webdav: vec![WebdavConnection {
                id: "..".into(),
                name: "..".into(),
                url: "https://a.example/dav".into(),
                ..Default::default()
            }],
            ..Settings::default()
        }
        .normalize();
        assert_eq!(settings.webdav.len(), 1);
        assert_ne!(settings.webdav[0].id, "..");
        assert_ne!(settings.webdav[0].id, ".");
        assert!(!settings.webdav[0].id.is_empty());
    }

    #[test]
    fn template_and_inline_rules_parse() {
        let seed: FileSettings = toml_edit::de::from_str(TEMPLATE).unwrap();
        assert!(seed.external_preview.is_empty());
        assert_eq!(seed.list_size_width, 96);
        assert_eq!(seed.list_time_width, 142);
        assert_eq!(seed.drive_capacity_width, 150);
        assert_eq!(seed.drive_free_width, 84);
        assert_eq!(seed.tab_font_family, "");
        assert_eq!(seed.tab_font_size, 12);
        assert_eq!(seed.list_font_size, 13);
        assert_eq!(seed.nav_font_size, 12);
        assert_eq!(seed.icon_size, 20);
        assert_eq!(seed.icon_theme, "system");
        let legacy: FileSettings = toml_edit::de::from_str("language = \"en\"").unwrap();
        assert_eq!(legacy.list_size_width, 96);
        assert_eq!(legacy.list_time_width, 142);
        assert_eq!(legacy.tab_font_size, 12);
        assert_eq!(legacy.list_font_size, 13);
        assert_eq!(legacy.nav_font_size, 12);
        assert_eq!(legacy.icon_size, 20);
        let text = r#"external_preview = [{ ext = "docx", command = '"C:\Tools\WINWORD.EXE" "{path}"' }]"#;
        let parsed: FileSettings = toml_edit::de::from_str(text).unwrap();
        assert_eq!(parsed.external_preview.len(), 1);
        assert_eq!(parsed.external_preview[0].ext, "docx");
        assert_eq!(
            parsed.external_preview[0].command,
            r#""C:\Tools\WINWORD.EXE" "{path}""#
        );

        let text = r#"shortcuts = [{ id = "search", keys = "ctrl+shift+f" }]"#;
        let parsed: FileSettings = toml_edit::de::from_str(text).unwrap();
        assert_eq!(parsed.shortcuts.len(), 1);
        assert_eq!(parsed.shortcuts[0].id, "search");
        assert_eq!(parsed.shortcuts[0].keys, "ctrl+shift+f");
    }
    #[test]
    fn lenient_u32_deserializes_floats_and_integers() {
        // Floating point widths from drag calculations must round into valid u32 without failing.
        let json = r#"{"listSizeWidth": 434.90909090909093, "sidebarWidth": 250.2, "previewWidth": "320"}"#;
        let parsed: Settings = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.list_size_width, 435);
        assert_eq!(parsed.sidebar_width, 250);
        assert_eq!(parsed.preview_width, 320);
    }
    #[test]
    fn reclaim_memory_defaults_to_false() {
        assert!(!Settings::default().reclaim_memory);
        let parsed: FileSettings = toml_edit::de::from_str(TEMPLATE).unwrap();
        assert!(!parsed.reclaim_memory);
        let json = r#"{"reclaimMemory": true}"#;
        let parsed_json: Settings = serde_json::from_str(json).unwrap();
        assert!(parsed_json.reclaim_memory);
    }

    #[test]
    fn legacy_text_preview_budget_is_migrated_once() {
        // Files written before the schema marker: the old 8 KB default becomes 256 KB.
        let old: FileSettings = toml_edit::de::from_str(
            "language = \"zh-CN\"\npreview_text_kb = 8\n",
        )
        .unwrap();
        let migrated = Settings::from(old).normalize();
        assert_eq!(migrated.preview_text_kb, DEFAULT_PREVIEW_TEXT_KB);
        assert_eq!(migrated.settings_version, SETTINGS_VERSION);

        // A versioned file keeps a deliberate 8 KB choice.
        let current: FileSettings = toml_edit::de::from_str(
            "settings_version = 1\nlanguage = \"zh-CN\"\npreview_text_kb = 8\n",
        )
        .unwrap();
        let kept = Settings::from(current).normalize();
        assert_eq!(kept.preview_text_kb, 8);

        // A different small value from a version-0 file is left alone too.
        let other: FileSettings = toml_edit::de::from_str(
            "language = \"zh-CN\"\npreview_text_kb = 16\n",
        )
        .unwrap();
        assert_eq!(Settings::from(other).normalize().preview_text_kb, 16);
    }

    #[test]
    fn missing_ipc_fields_use_settings_defaults() {
        // A field-level `#[serde(default)]` overrides the container default with the
        // field type's zero. That silently disabled background updates
        // (`update_interval_hours = 0`) whenever a payload was incomplete.
        let parsed: Settings = serde_json::from_str(r#"{"sidebarWidth": 500}"#).unwrap();
        let defaults = Settings::default();
        assert_eq!(parsed.sidebar_width, 500);
        assert_eq!(parsed.update_interval_hours, defaults.update_interval_hours);
        assert_eq!(parsed.preview_width, defaults.preview_width);
        assert_eq!(parsed.undo_limit, defaults.undo_limit);
        assert_eq!(parsed.closed_tab_limit, defaults.closed_tab_limit);
    }
}
