use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    app_icon::{CLASSIC_BLUE_ICON_PALETTE, DEFAULT_ICON_PALETTE, IconPalette},
    config::RimeThemeMode,
};

pub const DEFAULT_UI_THEME: &str = "firefly_cockpit";

const MAX_THEME_ID_LEN: usize = 48;
const MAX_CUSTOM_THEME_FILES: usize = 32;
const MAX_CUSTOM_THEME_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UiColorMode {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ThemePreviewSwatches {
    pub light_app: String,
    pub light_sidebar: String,
    pub light_surface: String,
    pub light_accent: String,
    pub light_spark: String,
    pub dark_app: String,
    pub dark_sidebar: String,
    pub dark_surface: String,
    pub dark_accent: String,
    pub dark_spark: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub struct ThemeIconSpec {
    pub top: [u8; 3],
    pub middle: [u8; 3],
    pub bottom: [u8; 3],
    pub mark: [u8; 3],
    pub rim: [u8; 3],
}

impl ThemeIconSpec {
    pub const fn to_icon_palette(self) -> IconPalette {
        IconPalette {
            top: [self.top[0] as f32, self.top[1] as f32, self.top[2] as f32],
            middle: [
                self.middle[0] as f32,
                self.middle[1] as f32,
                self.middle[2] as f32,
            ],
            bottom: [
                self.bottom[0] as f32,
                self.bottom[1] as f32,
                self.bottom[2] as f32,
            ],
            mark: [
                self.mark[0] as f32,
                self.mark[1] as f32,
                self.mark[2] as f32,
            ],
            rim: [self.rim[0] as f32, self.rim[1] as f32, self.rim[2] as f32],
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ThemeRadii {
    pub panel: u16,
    pub control: u16,
    pub input: u16,
    pub card: u16,
    pub pill: u16,
    pub badge: u16,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ThemeModeColors {
    pub bg_app: String,
    pub bg_sidebar: String,
    pub bg_surface: String,
    pub bg_elevated: String,
    pub bg_field: String,
    pub border_subtle: String,
    pub border_strong: String,
    pub text_primary: String,
    pub text_secondary: String,
    pub text_muted: String,
    pub accent: String,
    pub accent_hover: String,
    pub accent_active: String,
    pub on_accent: String,
    pub accent_soft: String,
    pub accent_text: String,
    pub spark: String,
    pub spark_on: String,
    pub sidebar_text: String,
    pub sidebar_muted: String,
    pub sidebar_border: String,
    pub sidebar_hover: String,
    pub sidebar_active_bg: String,
    pub sidebar_active_text: String,
    pub sidebar_card_bg: String,
    pub sidebar_card_border: String,
    pub success: String,
    pub success_soft: String,
    pub success_text: String,
    pub warning: String,
    pub warning_soft: String,
    pub warning_text: String,
    pub danger: String,
    pub danger_soft: String,
    pub danger_text: String,
    pub shadow_color: String,
    #[serde(default)]
    pub mark_fg: Option<String>,
    #[serde(default)]
    pub mark_bg: Option<String>,
    #[serde(default)]
    pub mark_border: Option<String>,
    #[serde(default)]
    pub on_danger: Option<String>,
    #[serde(default)]
    pub on_success: Option<String>,
    #[serde(default)]
    pub sidebar_warning: Option<String>,
    #[serde(default)]
    pub sidebar_dot_on: Option<String>,
    pub dwm_caption: [u8; 3],
    pub dwm_border: [u8; 3],
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HudRgbPalette {
    pub dark_mode: bool,
    pub surface: [u8; 3],
    pub border: [u8; 3],
    pub divider: [u8; 3],
    pub text_primary: [u8; 3],
    pub text_muted: [u8; 3],
    pub accent: [u8; 3],
    pub accent_hover: [u8; 3],
    pub accent_pressed: [u8; 3],
    pub on_accent: [u8; 3],
    pub pod_bg: [u8; 3],
    pub pod_btn_hover: [u8; 3],
    pub pod_btn_pressed: [u8; 3],
    pub pod_btn_fg: [u8; 3],
    pub pod_btn_hover_fg: [u8; 3],
    pub pod_btn_disabled_text: [u8; 3],
    pub active_tint_bg: [u8; 3],
    pub active_tint_hover: [u8; 3],
    pub active_tint_fg: [u8; 3],
    pub think_on_bg: [u8; 3],
    pub think_on_hover: [u8; 3],
    pub think_on_fg: [u8; 3],
    pub close_hover_bg: [u8; 3],
    pub close_hover_fg: [u8; 3],
    pub scroll_thumb: [u8; 3],
    pub scroll_thumb_hover: [u8; 3],
    pub status_ready: [u8; 3],
    pub status_loading: [u8; 3],
    pub status_thinking: [u8; 3],
    pub status_error: [u8; 3],
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ThemeDefinition {
    pub id: String,
    pub name: String,
    pub subtitle: String,
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub builtin: bool,
    #[serde(default)]
    pub suggested_rime_mode: Option<RimeThemeMode>,
    pub preview: ThemePreviewSwatches,
    pub icon: ThemeIconSpec,
    pub radii: ThemeRadii,
    pub light: ThemeModeColors,
    pub dark: ThemeModeColors,
    pub hud_light: HudRgbPalette,
    pub hud_dark: HudRgbPalette,
}

#[derive(Clone, Debug, Serialize)]
pub struct PublicThemeInfo {
    pub id: String,
    pub name: String,
    pub subtitle: String,
    pub description: String,
    pub tags: Vec<String>,
    pub builtin: bool,
    pub suggested_rime_mode: Option<RimeThemeMode>,
    pub preview: ThemePreviewSwatches,
}

#[derive(Clone, Debug)]
pub struct ThemeVisualSnapshot {
    pub theme_id: String,
    pub color_mode: UiColorMode,
    pub dark_mode: bool,
    pub is_builtin: bool,
    pub icon: IconPalette,
    pub dwm_caption: [u8; 3],
    pub dwm_border: [u8; 3],
    pub bg_app: [u8; 3],
}

pub fn is_valid_theme_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_THEME_ID_LEN
        && bytes[0].is_ascii_alphanumeric()
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

pub fn is_safe_css_color(value: &str) -> bool {
    let v = value.trim();
    if v.is_empty() || v.len() > 64 {
        return false;
    }
    if v.contains([';', '{', '}', '<', '>', '"', '\'', '\\', '\n', '\r']) {
        return false;
    }
    if v == "transparent" {
        return true;
    }
    if let Some(hex) = v.strip_prefix('#') {
        return matches!(hex.len(), 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    if let Some(inner) = v
        .strip_prefix("rgb(")
        .or_else(|| v.strip_prefix("rgba("))
        .and_then(|s| s.strip_suffix(')'))
    {
        return !inner.is_empty()
            && inner
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b',' | b'.' | b'%' | b'/' | b' '));
    }
    false
}

pub fn parse_hex_rgb(value: &str) -> Option<[u8; 3]> {
    let hex = value.trim().strip_prefix('#')?;
    if !matches!(hex.len(), 6 | 8) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

pub fn resolve_dark_mode(mode: UiColorMode) -> bool {
    match mode {
        UiColorMode::Light => false,
        UiColorMode::Dark => true,
        UiColorMode::System => system_prefers_dark(),
    }
}

#[cfg(windows)]
fn system_prefers_dark() -> bool {
    use windows::{
        Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
        core::w,
    };
    let mut light = 1u32;
    let mut len = size_of::<u32>() as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut light).cast()),
            Some(&mut len),
        )
    }
    .is_ok();
    ok && light == 0
}

#[cfg(not(windows))]
fn system_prefers_dark() -> bool {
    false
}

impl ThemeModeColors {
    pub fn resolved_mark_fg(&self) -> &str {
        self.mark_fg.as_deref().unwrap_or(&self.on_accent)
    }

    pub fn resolved_mark_bg(&self) -> &str {
        self.mark_bg.as_deref().unwrap_or(&self.accent)
    }

    pub fn resolved_mark_border(&self) -> &str {
        self.mark_border.as_deref().unwrap_or("transparent")
    }

    pub fn resolved_on_danger(&self) -> &str {
        self.on_danger.as_deref().unwrap_or("#ffffff")
    }

    pub fn resolved_on_success(&self) -> &str {
        self.on_success.as_deref().unwrap_or("#ffffff")
    }

    pub fn resolved_sidebar_warning(&self) -> &str {
        self.sidebar_warning.as_deref().unwrap_or(&self.warning_text)
    }

    pub fn resolved_sidebar_dot_on(&self) -> &str {
        self.sidebar_dot_on.as_deref().unwrap_or(&self.spark)
    }

    fn validate(&self) -> bool {
        let required_ok = [
            &self.bg_app,
            &self.bg_sidebar,
            &self.bg_surface,
            &self.bg_elevated,
            &self.bg_field,
            &self.border_subtle,
            &self.border_strong,
            &self.text_primary,
            &self.text_secondary,
            &self.text_muted,
            &self.accent,
            &self.accent_hover,
            &self.accent_active,
            &self.on_accent,
            &self.accent_soft,
            &self.accent_text,
            &self.spark,
            &self.spark_on,
            &self.sidebar_text,
            &self.sidebar_muted,
            &self.sidebar_border,
            &self.sidebar_hover,
            &self.sidebar_active_bg,
            &self.sidebar_active_text,
            &self.sidebar_card_bg,
            &self.sidebar_card_border,
            &self.success,
            &self.success_soft,
            &self.success_text,
            &self.warning,
            &self.warning_soft,
            &self.warning_text,
            &self.danger,
            &self.danger_soft,
            &self.danger_text,
            &self.shadow_color,
        ]
        .into_iter()
        .all(|c| is_safe_css_color(c));
        let optional_ok = [
            &self.mark_fg,
            &self.mark_bg,
            &self.mark_border,
            &self.on_danger,
            &self.on_success,
            &self.sidebar_warning,
            &self.sidebar_dot_on,
        ]
        .into_iter()
        .all(|opt| opt.as_deref().is_none_or(is_safe_css_color));
        required_ok && optional_ok
    }
}

impl ThemeDefinition {
    fn validate_external(&self) -> bool {
        if !is_valid_theme_id(&self.id)
            || self.name.trim().is_empty()
            || self.name.len() > 64
            || self.subtitle.len() > 96
            || self.description.len() > 280
            || self.tags.len() > 8
        {
            return false;
        }
        let radii = &self.radii;
        if [
            radii.panel,
            radii.control,
            radii.input,
            radii.card,
            radii.pill,
            radii.badge,
        ]
        .into_iter()
        .any(|r| r > 999)
        {
            return false;
        }
        let p = &self.preview;
        let preview_ok = [
            &p.light_app,
            &p.light_sidebar,
            &p.light_surface,
            &p.light_accent,
            &p.light_spark,
            &p.dark_app,
            &p.dark_sidebar,
            &p.dark_surface,
            &p.dark_accent,
            &p.dark_spark,
        ]
        .into_iter()
        .all(|c| is_safe_css_color(c));
        preview_ok && self.light.validate() && self.dark.validate()
    }

    pub fn to_public(&self) -> PublicThemeInfo {
        PublicThemeInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            subtitle: self.subtitle.clone(),
            description: self.description.clone(),
            tags: self.tags.clone(),
            builtin: self.builtin,
            suggested_rime_mode: self.suggested_rime_mode,
            preview: self.preview.clone(),
        }
    }

    pub fn render_css_rules(&self) -> Vec<String> {
        let mut rules = Vec::with_capacity(3);
        let ld = |light: &str, dark: &str| {
            if light == dark {
                light.to_owned()
            } else {
                format!("light-dark({light},{dark})")
            }
        };
        let (l, d, r, p) = (&self.light, &self.dark, &self.radii, &self.preview);
        let selector = if self.id == DEFAULT_UI_THEME {
            format!(":root,html[data-ui-theme=\"{}\"]", self.id)
        } else {
            format!("html[data-ui-theme=\"{}\"]", self.id)
        };
        let main_rule = format!(
            concat!(
                "{selector}{{",
                "--bg-app:{bg_app};--bg-sidebar:{bg_sidebar};--bg-surface:{bg_surface};",
                "--bg-elevated:{bg_elevated};--bg-field:{bg_field};",
                "--border-subtle:{border_subtle};--border-strong:{border_strong};",
                "--text-primary:{text_primary};--text-secondary:{text_secondary};--text-muted:{text_muted};",
                "--accent:{accent};--accent-hover:{accent_hover};--accent-active:{accent_active};",
                "--on-accent:{on_accent};--accent-soft:{accent_soft};--accent-text:{accent_text};",
                "--spark:{spark};--spark-on:{spark_on};",
                "--mark-fg:{mark_fg};--mark-bg:{mark_bg};--mark-border:{mark_border};",
                "--sidebar-text:{sidebar_text};--sidebar-muted:{sidebar_muted};--sidebar-border:{sidebar_border};",
                "--sidebar-hover:{sidebar_hover};--sidebar-active-bg:{sidebar_active_bg};--sidebar-active-text:{sidebar_active_text};",
                "--sidebar-card-bg:{sidebar_card_bg};--sidebar-card-border:{sidebar_card_border};",
                "--sidebar-warning:{sidebar_warning};--sidebar-dot-on:{sidebar_dot_on};",
                "--success:{success};--on-success:{on_success};--success-soft:{success_soft};--success-text:{success_text};",
                "--warning:{warning};--warning-soft:{warning_soft};--warning-text:{warning_text};",
                "--danger:{danger};--on-danger:{on_danger};--danger-soft:{danger_soft};--danger-text:{danger_text};",
                "--shadow:0 2px 10px {shadow_color};",
                "--r-panel:{rp}px;--r-control:{rc}px;--r-input:{ri}px;--r-card:{rk}px;--r-pill:{rl}px;--r-badge:{rb}px;",
                "}}"
            ),
            selector = selector,
            bg_app = ld(&l.bg_app, &d.bg_app),
            bg_sidebar = ld(&l.bg_sidebar, &d.bg_sidebar),
            bg_surface = ld(&l.bg_surface, &d.bg_surface),
            bg_elevated = ld(&l.bg_elevated, &d.bg_elevated),
            bg_field = ld(&l.bg_field, &d.bg_field),
            border_subtle = ld(&l.border_subtle, &d.border_subtle),
            border_strong = ld(&l.border_strong, &d.border_strong),
            text_primary = ld(&l.text_primary, &d.text_primary),
            text_secondary = ld(&l.text_secondary, &d.text_secondary),
            text_muted = ld(&l.text_muted, &d.text_muted),
            accent = ld(&l.accent, &d.accent),
            accent_hover = ld(&l.accent_hover, &d.accent_hover),
            accent_active = ld(&l.accent_active, &d.accent_active),
            on_accent = ld(&l.on_accent, &d.on_accent),
            accent_soft = ld(&l.accent_soft, &d.accent_soft),
            accent_text = ld(&l.accent_text, &d.accent_text),
            spark = ld(&l.spark, &d.spark),
            spark_on = ld(&l.spark_on, &d.spark_on),
            mark_fg = ld(l.resolved_mark_fg(), d.resolved_mark_fg()),
            mark_bg = ld(l.resolved_mark_bg(), d.resolved_mark_bg()),
            mark_border = ld(l.resolved_mark_border(), d.resolved_mark_border()),
            sidebar_text = ld(&l.sidebar_text, &d.sidebar_text),
            sidebar_muted = ld(&l.sidebar_muted, &d.sidebar_muted),
            sidebar_border = ld(&l.sidebar_border, &d.sidebar_border),
            sidebar_hover = ld(&l.sidebar_hover, &d.sidebar_hover),
            sidebar_active_bg = ld(&l.sidebar_active_bg, &d.sidebar_active_bg),
            sidebar_active_text = ld(&l.sidebar_active_text, &d.sidebar_active_text),
            sidebar_card_bg = ld(&l.sidebar_card_bg, &d.sidebar_card_bg),
            sidebar_card_border = ld(&l.sidebar_card_border, &d.sidebar_card_border),
            sidebar_warning = ld(l.resolved_sidebar_warning(), d.resolved_sidebar_warning()),
            sidebar_dot_on = ld(l.resolved_sidebar_dot_on(), d.resolved_sidebar_dot_on()),
            success = ld(&l.success, &d.success),
            on_success = ld(l.resolved_on_success(), d.resolved_on_success()),
            success_soft = ld(&l.success_soft, &d.success_soft),
            success_text = ld(&l.success_text, &d.success_text),
            warning = ld(&l.warning, &d.warning),
            warning_soft = ld(&l.warning_soft, &d.warning_soft),
            warning_text = ld(&l.warning_text, &d.warning_text),
            danger = ld(&l.danger, &d.danger),
            on_danger = ld(l.resolved_on_danger(), d.resolved_on_danger()),
            danger_soft = ld(&l.danger_soft, &d.danger_soft),
            danger_text = ld(&l.danger_text, &d.danger_text),
            shadow_color = ld(&l.shadow_color, &d.shadow_color),
            rp = r.panel,
            rc = r.control,
            ri = r.input,
            rk = r.card,
            rl = r.pill,
            rb = r.badge,
        );
        rules.push(main_rule);
        let swatch_rule = format!(
            ".theme-card[data-preview-theme=\"{id}\"]{{--pv-app:{app};--pv-side:{side};--pv-surf:{surf};--pv-acc:{acc};--pv-spark:{sp};--pv-r:{rk}px;}}",
            id = self.id,
            app = ld(&p.light_app, &p.dark_app),
            side = ld(&p.light_sidebar, &p.dark_sidebar),
            surf = ld(&p.light_surface, &p.dark_surface),
            acc = ld(&p.light_accent, &p.dark_accent),
            sp = ld(&p.light_spark, &p.dark_spark),
            rk = r.card.min(18),
        );
        rules.push(swatch_rule);
        let chip_rule = format!(
            ".theme-swatch-dot[data-swatch-theme=\"{id}\"]{{--pv-side:{side};--pv-acc:{acc};--pv-spark:{sp};}}",
            id = self.id,
            side = ld(&p.light_sidebar, &p.dark_sidebar),
            acc = ld(&p.light_accent, &p.dark_accent),
            sp = ld(&p.light_spark, &p.dark_spark),
        );
        rules.push(chip_rule);
        rules
    }
}

pub struct ThemeRegistry {
    themes: Vec<ThemeDefinition>,
    themes_dir: Option<PathBuf>,
}

impl ThemeRegistry {
    pub fn builtins_only() -> Self {
        Self {
            themes: builtin_themes(),
            themes_dir: None,
        }
    }

    pub fn load(data_dir: &Path) -> Self {
        let mut themes = builtin_themes();
        let themes_dir = data_dir.join("themes");
        if let Ok(entries) = fs::read_dir(&themes_dir) {
            let mut paths: Vec<PathBuf> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
                })
                .collect();
            paths.sort();
            for path in paths.into_iter().take(MAX_CUSTOM_THEME_FILES) {
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink()
                    || !meta.is_file()
                    || meta.len() > MAX_CUSTOM_THEME_BYTES
                {
                    continue;
                }
                let Ok(bytes) = fs::read(&path) else {
                    continue;
                };
                let Ok(mut custom) = serde_json::from_slice::<ThemeDefinition>(&bytes) else {
                    continue;
                };
                custom.builtin = false;
                if !custom.validate_external()
                    || themes.iter().any(|existing| existing.id == custom.id)
                {
                    continue;
                }
                themes.push(custom);
            }
        }
        Self {
            themes,
            themes_dir: Some(themes_dir),
        }
    }

    pub fn resolve(&self, id: &str) -> &ThemeDefinition {
        self.themes
            .iter()
            .find(|t| t.id == id)
            .or_else(|| self.themes.iter().find(|t| t.id == DEFAULT_UI_THEME))
            .expect("built-in themes always include default")
    }

    pub fn public_list(&self) -> Vec<PublicThemeInfo> {
        self.themes.iter().map(ThemeDefinition::to_public).collect()
    }

    pub fn themes_dir(&self) -> Option<&Path> {
        self.themes_dir.as_deref()
    }

    pub fn all_theme_rules(&self) -> Vec<String> {
        self.themes
            .iter()
            .flat_map(ThemeDefinition::render_css_rules)
            .collect()
    }

    pub fn render_all_themes_css(&self) -> String {
        self.all_theme_rules().join("\n")
    }

    pub fn custom_theme_rules(&self) -> Vec<String> {
        self.themes
            .iter()
            .filter(|t| !t.builtin)
            .flat_map(ThemeDefinition::render_css_rules)
            .collect()
    }

    pub fn render_custom_themes_css(&self) -> String {
        self.custom_theme_rules().join("\n")
    }

    pub fn visual_snapshot(&self, theme_id: &str, color_mode: UiColorMode) -> ThemeVisualSnapshot {
        let def = self.resolve(theme_id);
        let dark_mode = resolve_dark_mode(color_mode);
        let colors = if dark_mode { &def.dark } else { &def.light };
        let bg_app = parse_hex_rgb(&colors.bg_app).unwrap_or(colors.dwm_caption);
        ThemeVisualSnapshot {
            theme_id: def.id.clone(),
            color_mode,
            dark_mode,
            is_builtin: def.builtin,
            icon: def.icon.to_icon_palette(),
            dwm_caption: colors.dwm_caption,
            dwm_border: colors.dwm_border,
            bg_app,
        }
    }

    pub fn hud_rgb_for(&self, theme_id: &str, color_mode: UiColorMode) -> &HudRgbPalette {
        let def = self.resolve(theme_id);
        if resolve_dark_mode(color_mode) {
            &def.hud_dark
        } else {
            &def.hud_light
        }
    }

    #[cfg(windows)]
    pub fn recall_hud_theme(
        &self,
        theme_id: &str,
        color_mode: UiColorMode,
    ) -> typeriary_poc_hud_win::win_hud::HudTheme {
        let def = self.resolve(theme_id);
        let dark = resolve_dark_mode(color_mode);
        let colors = if dark { &def.dark } else { &def.light };
        let hud = if dark { &def.hud_dark } else { &def.hud_light };
        let bg = parse_hex_rgb(&colors.bg_surface).unwrap_or(hud.surface);
        let input_bg = parse_hex_rgb(&colors.bg_field).unwrap_or(hud.surface);
        let list_bg = parse_hex_rgb(&colors.bg_app).unwrap_or(bg);
        let border = hud.border;
        let text = hud.text_primary;
        let text_muted = hud.text_muted;
        let accent = hud.accent;
        let on_accent = hud.on_accent;
        let selection_bg = if def.id == "classic_fluent" {
            accent
        } else {
            hud.pod_bg
        };
        let selection_text = if selection_bg == accent {
            on_accent
        } else {
            hud.pod_btn_hover_fg
        };
        typeriary_poc_hud_win::win_hud::HudTheme {
            bg,
            input_bg,
            list_bg,
            border,
            text,
            text_muted,
            accent,
            on_accent,
            selection_bg,
            selection_text,
            dark_mode: dark,
        }
    }
}

pub fn builtin_themes() -> Vec<ThemeDefinition> {
    vec![firefly_cockpit(), firefly_aster(), classic_fluent()]
}

fn firefly_cockpit() -> ThemeDefinition {
    ThemeDefinition {
        id: "firefly_cockpit".into(),
        name: "萤光撞色舱".into(),
        subtitle: "蔚来 firefly「萤光派对」标志色".into(),
        description: "黑曜石撞色侧栏 × 柔紫雾阅读画布，搭配荧光青绿高亮与全胶囊控件，与小狼毫/翻译条保持同一视觉语言。".into(),
        tags: vec!["默认".into(), "高辨识".into(), "真胶囊".into()],
        builtin: true,
        suggested_rime_mode: Some(RimeThemeMode::FireflyInline),
        preview: ThemePreviewSwatches {
            light_app: "#f4f1fc".into(),
            light_sidebar: "#171624".into(),
            light_surface: "#ffffff".into(),
            light_accent: "#1b1c24".into(),
            light_spark: "#d4f542".into(),
            dark_app: "#151621".into(),
            dark_sidebar: "#101018".into(),
            dark_surface: "#1d1e2d".into(),
            dark_accent: "#d4f542".into(),
            dark_spark: "#a89bff".into(),
        },
        icon: ThemeIconSpec {
            top: [
                DEFAULT_ICON_PALETTE.top[0] as u8,
                DEFAULT_ICON_PALETTE.top[1] as u8,
                DEFAULT_ICON_PALETTE.top[2] as u8,
            ],
            middle: [
                DEFAULT_ICON_PALETTE.middle[0] as u8,
                DEFAULT_ICON_PALETTE.middle[1] as u8,
                DEFAULT_ICON_PALETTE.middle[2] as u8,
            ],
            bottom: [
                DEFAULT_ICON_PALETTE.bottom[0] as u8,
                DEFAULT_ICON_PALETTE.bottom[1] as u8,
                DEFAULT_ICON_PALETTE.bottom[2] as u8,
            ],
            mark: [
                DEFAULT_ICON_PALETTE.mark[0] as u8,
                DEFAULT_ICON_PALETTE.mark[1] as u8,
                DEFAULT_ICON_PALETTE.mark[2] as u8,
            ],
            rim: [
                DEFAULT_ICON_PALETTE.rim[0] as u8,
                DEFAULT_ICON_PALETTE.rim[1] as u8,
                DEFAULT_ICON_PALETTE.rim[2] as u8,
            ],
        },
        radii: ThemeRadii {
            panel: 20,
            control: 999,
            input: 12,
            card: 14,
            pill: 999,
            badge: 999,
        },
        light: ThemeModeColors {
            bg_app: "#f4f1fc".into(),
            bg_sidebar: "#171624".into(),
            bg_surface: "#ffffff".into(),
            bg_elevated: "#ebe5fa".into(),
            bg_field: "#faf9fe".into(),
            border_subtle: "#dad1f5".into(),
            border_strong: "#b4a6e4".into(),
            text_primary: "#1b1c24".into(),
            text_secondary: "#4b4766".into(),
            text_muted: "#575274".into(),
            accent: "#1b1c24".into(),
            accent_hover: "#2b2c3b".into(),
            accent_active: "#111218".into(),
            on_accent: "#ffffff".into(),
            accent_soft: "rgba(98,80,224,0.12)".into(),
            accent_text: "#503ec9".into(),
            spark: "#d4f542".into(),
            spark_on: "#15161d".into(),
            sidebar_text: "#f3f0fc".into(),
            sidebar_muted: "#b5afd2".into(),
            sidebar_border: "rgba(203,193,245,0.14)".into(),
            sidebar_hover: "#242236".into(),
            sidebar_active_bg: "#d4f542".into(),
            sidebar_active_text: "#15161d".into(),
            sidebar_card_bg: "#211f33".into(),
            sidebar_card_border: "rgba(203,193,245,0.18)".into(),
            success: "#0b875b".into(),
            success_soft: "rgba(11,135,91,0.12)".into(),
            success_text: "#066c47".into(),
            warning: "#b45309".into(),
            warning_soft: "rgba(180,83,9,0.12)".into(),
            warning_text: "#8f3f05".into(),
            danger: "#c81e3d".into(),
            danger_soft: "rgba(200,30,61,0.11)".into(),
            danger_text: "#a81430".into(),
            shadow_color: "rgba(27,24,52,0.06)".into(),
            mark_fg: Some("#d4f542".into()),
            mark_bg: Some("#211f33".into()),
            mark_border: Some("rgba(203,193,245,0.18)".into()),
            on_danger: Some("#ffffff".into()),
            on_success: Some("#ffffff".into()),
            sidebar_warning: Some("#fcda56".into()),
            sidebar_dot_on: Some("#d4f542".into()),
            dwm_caption: [244, 241, 252],
            dwm_border: [203, 193, 245],
        },
        dark: ThemeModeColors {
            bg_app: "#151621".into(),
            bg_sidebar: "#101018".into(),
            bg_surface: "#1d1e2d".into(),
            bg_elevated: "#262538".into(),
            bg_field: "#12131d".into(),
            border_subtle: "#343052".into(),
            border_strong: "#4b4575".into(),
            text_primary: "#f4f2fc".into(),
            text_secondary: "#b8b3d2".into(),
            text_muted: "#a09abb".into(),
            accent: "#d4f542".into(),
            accent_hover: "#e0fa60".into(),
            accent_active: "#bce02c".into(),
            on_accent: "#15161d".into(),
            accent_soft: "rgba(168,155,255,0.16)".into(),
            accent_text: "#c1b6ff".into(),
            spark: "#d4f542".into(),
            spark_on: "#15161d".into(),
            sidebar_text: "#f4f2fc".into(),
            sidebar_muted: "#a7a1c4".into(),
            sidebar_border: "rgba(168,155,255,0.14)".into(),
            sidebar_hover: "#1e1d2e".into(),
            sidebar_active_bg: "#d4f542".into(),
            sidebar_active_text: "#15161d".into(),
            sidebar_card_bg: "#181826".into(),
            sidebar_card_border: "#322e4f".into(),
            success: "#d4f542".into(),
            success_soft: "rgba(212,245,66,0.14)".into(),
            success_text: "#d4f542".into(),
            warning: "#fcda56".into(),
            warning_soft: "rgba(252,218,86,0.14)".into(),
            warning_text: "#fcda56".into(),
            danger: "#ff7a8a".into(),
            danger_soft: "rgba(255,122,138,0.15)".into(),
            danger_text: "#ff8c9a".into(),
            shadow_color: "rgba(0,0,0,0.34)".into(),
            mark_fg: Some("#d4f542".into()),
            mark_bg: Some("#181826".into()),
            mark_border: Some("#322e4f".into()),
            on_danger: Some("#15161d".into()),
            on_success: Some("#15161d".into()),
            sidebar_warning: Some("#fcda56".into()),
            sidebar_dot_on: Some("#d4f542".into()),
            dwm_caption: [21, 22, 33],
            dwm_border: [70, 63, 112],
        },
        hud_light: HudRgbPalette {
            dark_mode: false,
            surface: [245, 242, 255],
            border: [203, 193, 245],
            divider: [218, 210, 244],
            text_primary: [27, 28, 36],
            text_muted: [88, 79, 126],
            accent: [212, 245, 66],
            accent_hover: [224, 250, 96],
            accent_pressed: [188, 224, 44],
            on_accent: [21, 22, 29],
            pod_bg: [27, 28, 36],
            pod_btn_hover: [45, 47, 64],
            pod_btn_pressed: [62, 64, 88],
            pod_btn_fg: [216, 210, 242],
            pod_btn_hover_fg: [255, 255, 255],
            pod_btn_disabled_text: [144, 140, 168],
            active_tint_bg: [98, 80, 224],
            active_tint_hover: [110, 92, 232],
            active_tint_fg: [255, 255, 255],
            think_on_bg: [212, 245, 66],
            think_on_hover: [224, 250, 96],
            think_on_fg: [21, 22, 29],
            close_hover_bg: [120, 32, 48],
            close_hover_fg: [255, 216, 220],
            scroll_thumb: [176, 166, 216],
            scroll_thumb_hover: [98, 80, 224],
            status_ready: [16, 128, 68],
            status_loading: [96, 76, 220],
            status_thinking: [164, 78, 8],
            status_error: [188, 24, 52],
        },
        hud_dark: HudRgbPalette {
            dark_mode: true,
            surface: [23, 24, 32],
            border: [70, 63, 112],
            divider: [54, 50, 82],
            text_primary: [245, 243, 255],
            text_muted: [168, 162, 198],
            accent: [212, 245, 66],
            accent_hover: [224, 250, 96],
            accent_pressed: [188, 224, 44],
            on_accent: [21, 22, 29],
            pod_bg: [42, 38, 68],
            pod_btn_hover: [58, 52, 94],
            pod_btn_pressed: [72, 65, 114],
            pod_btn_fg: [220, 214, 248],
            pod_btn_hover_fg: [255, 255, 255],
            pod_btn_disabled_text: [156, 150, 190],
            active_tint_bg: [98, 80, 224],
            active_tint_hover: [110, 92, 232],
            active_tint_fg: [255, 255, 255],
            think_on_bg: [212, 245, 66],
            think_on_hover: [224, 250, 96],
            think_on_fg: [21, 22, 29],
            close_hover_bg: [120, 32, 48],
            close_hover_fg: [255, 216, 220],
            scroll_thumb: [88, 82, 126],
            scroll_thumb_hover: [140, 125, 245],
            status_ready: [212, 245, 66],
            status_loading: [164, 150, 255],
            status_thinking: [252, 218, 86],
            status_error: [255, 118, 134],
        },
    }
}

fn firefly_aster() -> ThemeDefinition {
    ThemeDefinition {
        id: "firefly_aster".into(),
        name: "紫菀轻工作台".into(),
        subtitle: "柔雾薰衣草 · 长时阅读平衡版".into(),
        description: "浅暮紫雾与深炭紫同色系轻分层，电光薰衣草作主交互色，荧光青绿仅保留于运行状态灯与焦点微光，更素雅耐看。".into(),
        tags: vec!["柔和护眼".into(), "长文阅读".into(), "胶囊".into()],
        builtin: true,
        suggested_rime_mode: Some(RimeThemeMode::FireflyStacked),
        preview: ThemePreviewSwatches {
            light_app: "#f6f4fd".into(),
            light_sidebar: "#eee9fb".into(),
            light_surface: "#ffffff".into(),
            light_accent: "#5e4cd8".into(),
            light_spark: "#d4f542".into(),
            dark_app: "#13141f".into(),
            dark_sidebar: "#181927".into(),
            dark_surface: "#1f2031".into(),
            dark_accent: "#6452df".into(),
            dark_spark: "#d4f542".into(),
        },
        icon: ThemeIconSpec {
            top: [122, 104, 240],
            middle: [98, 80, 224],
            bottom: [74, 58, 186],
            mark: [255, 255, 255],
            rim: [212, 245, 66],
        },
        radii: ThemeRadii {
            panel: 18,
            control: 999,
            input: 11,
            card: 14,
            pill: 999,
            badge: 999,
        },
        light: ThemeModeColors {
            bg_app: "#f6f4fd".into(),
            bg_sidebar: "#eee9fb".into(),
            bg_surface: "#ffffff".into(),
            bg_elevated: "#eae3fa".into(),
            bg_field: "#fcfbfe".into(),
            border_subtle: "#d8cff6".into(),
            border_strong: "#b4a6e4".into(),
            text_primary: "#1c1b29".into(),
            text_secondary: "#4b4668".into(),
            text_muted: "#595377".into(),
            accent: "#5e4cd8".into(),
            accent_hover: "#4f3dc9".into(),
            accent_active: "#4333b5".into(),
            on_accent: "#ffffff".into(),
            accent_soft: "rgba(94,76,216,0.11)".into(),
            accent_text: "#4d3bc4".into(),
            spark: "#d4f542".into(),
            spark_on: "#15161d".into(),
            sidebar_text: "#1c1b29".into(),
            sidebar_muted: "#534e73".into(),
            sidebar_border: "#dad1f5".into(),
            sidebar_hover: "#e3daf8".into(),
            sidebar_active_bg: "#5e4cd8".into(),
            sidebar_active_text: "#ffffff".into(),
            sidebar_card_bg: "#ffffff".into(),
            sidebar_card_border: "#d5cbf4".into(),
            success: "#0b875b".into(),
            success_soft: "rgba(11,135,91,0.11)".into(),
            success_text: "#066c47".into(),
            warning: "#b45309".into(),
            warning_soft: "rgba(180,83,9,0.11)".into(),
            warning_text: "#8f3f05".into(),
            danger: "#c81e3d".into(),
            danger_soft: "rgba(200,30,61,0.10)".into(),
            danger_text: "#a81430".into(),
            shadow_color: "rgba(44,34,94,0.06)".into(),
            mark_fg: Some("#ffffff".into()),
            mark_bg: Some("#5e4cd8".into()),
            mark_border: Some("transparent".into()),
            on_danger: Some("#ffffff".into()),
            on_success: Some("#ffffff".into()),
            sidebar_warning: Some("#8f3f05".into()),
            sidebar_dot_on: Some("#0b875b".into()),
            dwm_caption: [246, 244, 253],
            dwm_border: [214, 205, 246],
        },
        dark: ThemeModeColors {
            bg_app: "#13141f".into(),
            bg_sidebar: "#181927".into(),
            bg_surface: "#1f2031".into(),
            bg_elevated: "#292a40".into(),
            bg_field: "#151624".into(),
            border_subtle: "#363357".into(),
            border_strong: "#4e497a".into(),
            text_primary: "#f3f1fc".into(),
            text_secondary: "#b8b2d4".into(),
            text_muted: "#a09abd".into(),
            accent: "#6452df".into(),
            accent_hover: "#7160e8".into(),
            accent_active: "#5544cc".into(),
            on_accent: "#ffffff".into(),
            accent_soft: "rgba(148,134,255,0.16)".into(),
            accent_text: "#c7bdff".into(),
            spark: "#d4f542".into(),
            spark_on: "#15161d".into(),
            sidebar_text: "#f3f1fc".into(),
            sidebar_muted: "#a8a2c6".into(),
            sidebar_border: "#302d4c".into(),
            sidebar_hover: "#25263a".into(),
            sidebar_active_bg: "rgba(148,134,255,0.22)".into(),
            sidebar_active_text: "#ddd6ff".into(),
            sidebar_card_bg: "#1f2031".into(),
            sidebar_card_border: "#363357".into(),
            success: "#d4f542".into(),
            success_soft: "rgba(212,245,66,0.13)".into(),
            success_text: "#d4f542".into(),
            warning: "#fcda56".into(),
            warning_soft: "rgba(252,218,86,0.13)".into(),
            warning_text: "#fcda56".into(),
            danger: "#ff7a8a".into(),
            danger_soft: "rgba(255,122,138,0.14)".into(),
            danger_text: "#ff8c9a".into(),
            shadow_color: "rgba(0,0,0,0.32)".into(),
            mark_fg: Some("#ffffff".into()),
            mark_bg: Some("#6452df".into()),
            mark_border: Some("transparent".into()),
            on_danger: Some("#15161d".into()),
            on_success: Some("#15161d".into()),
            sidebar_warning: Some("#fcda56".into()),
            sidebar_dot_on: Some("#d4f542".into()),
            dwm_caption: [19, 20, 31],
            dwm_border: [60, 55, 97],
        },
        hud_light: HudRgbPalette {
            dark_mode: false,
            surface: [248, 246, 255],
            border: [196, 184, 242],
            divider: [220, 212, 245],
            text_primary: [28, 27, 41],
            text_muted: [86, 78, 120],
            accent: [94, 76, 216],
            accent_hover: [79, 61, 201],
            accent_pressed: [67, 51, 181],
            on_accent: [255, 255, 255],
            pod_bg: [232, 226, 252],
            pod_btn_hover: [214, 204, 246],
            pod_btn_pressed: [196, 184, 238],
            pod_btn_fg: [46, 40, 84],
            pod_btn_hover_fg: [22, 18, 46],
            pod_btn_disabled_text: [86, 78, 118],
            active_tint_bg: [94, 76, 216],
            active_tint_hover: [79, 61, 201],
            active_tint_fg: [255, 255, 255],
            think_on_bg: [212, 245, 66],
            think_on_hover: [224, 250, 96],
            think_on_fg: [21, 22, 29],
            close_hover_bg: [188, 24, 52],
            close_hover_fg: [255, 255, 255],
            scroll_thumb: [176, 166, 216],
            scroll_thumb_hover: [94, 76, 216],
            status_ready: [6, 108, 71],
            status_loading: [94, 76, 216],
            status_thinking: [164, 78, 8],
            status_error: [188, 24, 52],
        },
        hud_dark: HudRgbPalette {
            dark_mode: true,
            surface: [30, 31, 47],
            border: [74, 68, 116],
            divider: [56, 52, 86],
            text_primary: [243, 241, 252],
            text_muted: [168, 162, 198],
            accent: [100, 82, 223],
            accent_hover: [113, 96, 232],
            accent_pressed: [85, 68, 204],
            on_accent: [255, 255, 255],
            pod_bg: [42, 41, 66],
            pod_btn_hover: [58, 56, 90],
            pod_btn_pressed: [72, 70, 110],
            pod_btn_fg: [220, 214, 248],
            pod_btn_hover_fg: [255, 255, 255],
            pod_btn_disabled_text: [158, 152, 192],
            active_tint_bg: [100, 82, 223],
            active_tint_hover: [113, 96, 232],
            active_tint_fg: [255, 255, 255],
            think_on_bg: [212, 245, 66],
            think_on_hover: [224, 250, 96],
            think_on_fg: [21, 22, 29],
            close_hover_bg: [120, 32, 48],
            close_hover_fg: [255, 216, 220],
            scroll_thumb: [92, 86, 132],
            scroll_thumb_hover: [148, 134, 255],
            status_ready: [212, 245, 66],
            status_loading: [168, 155, 255],
            status_thinking: [252, 218, 86],
            status_error: [255, 118, 134],
        },
    }
}

fn classic_fluent() -> ThemeDefinition {
    ThemeDefinition {
        id: "classic_fluent".into(),
        name: "经典蓝 · Fluent".into(),
        subtitle: "原生清爽办公蓝".into(),
        description: "保留原有 Fluent 圆角几何与清爽蓝灰视觉，适合偏爱经典系统质感的用户。".into(),
        tags: vec!["经典".into(), "清爽蓝".into()],
        builtin: true,
        suggested_rime_mode: Some(RimeThemeMode::Default),
        preview: ThemePreviewSwatches {
            light_app: "#f8fafc".into(),
            light_sidebar: "#f1f5f9".into(),
            light_surface: "#ffffff".into(),
            light_accent: "#2563eb".into(),
            light_spark: "#059669".into(),
            dark_app: "#12141a".into(),
            dark_sidebar: "#161921".into(),
            dark_surface: "#1c1f28".into(),
            dark_accent: "#2563eb".into(),
            dark_spark: "#34d399".into(),
        },
        icon: ThemeIconSpec {
            top: [
                CLASSIC_BLUE_ICON_PALETTE.top[0] as u8,
                CLASSIC_BLUE_ICON_PALETTE.top[1] as u8,
                CLASSIC_BLUE_ICON_PALETTE.top[2] as u8,
            ],
            middle: [
                CLASSIC_BLUE_ICON_PALETTE.middle[0] as u8,
                CLASSIC_BLUE_ICON_PALETTE.middle[1] as u8,
                CLASSIC_BLUE_ICON_PALETTE.middle[2] as u8,
            ],
            bottom: [
                CLASSIC_BLUE_ICON_PALETTE.bottom[0] as u8,
                CLASSIC_BLUE_ICON_PALETTE.bottom[1] as u8,
                CLASSIC_BLUE_ICON_PALETTE.bottom[2] as u8,
            ],
            mark: [
                CLASSIC_BLUE_ICON_PALETTE.mark[0] as u8,
                CLASSIC_BLUE_ICON_PALETTE.mark[1] as u8,
                CLASSIC_BLUE_ICON_PALETTE.mark[2] as u8,
            ],
            rim: [
                CLASSIC_BLUE_ICON_PALETTE.rim[0] as u8,
                CLASSIC_BLUE_ICON_PALETTE.rim[1] as u8,
                CLASSIC_BLUE_ICON_PALETTE.rim[2] as u8,
            ],
        },
        radii: ThemeRadii {
            panel: 14,
            control: 7,
            input: 7,
            card: 10,
            pill: 9,
            badge: 999,
        },
        light: ThemeModeColors {
            bg_app: "#f8fafc".into(),
            bg_sidebar: "#f1f5f9".into(),
            bg_surface: "#ffffff".into(),
            bg_elevated: "#f1f5f9".into(),
            bg_field: "#ffffff".into(),
            border_subtle: "rgba(15,23,42,0.09)".into(),
            border_strong: "rgba(15,23,42,0.18)".into(),
            text_primary: "#0f172a".into(),
            text_secondary: "#475569".into(),
            text_muted: "#556274".into(),
            accent: "#2563eb".into(),
            accent_hover: "#1d4ed8".into(),
            accent_active: "#1e40af".into(),
            on_accent: "#ffffff".into(),
            accent_soft: "rgba(37,99,235,0.10)".into(),
            accent_text: "#1d4ed8".into(),
            spark: "#04704f".into(),
            spark_on: "#ffffff".into(),
            sidebar_text: "#0f172a".into(),
            sidebar_muted: "#475569".into(),
            sidebar_border: "rgba(15,23,42,0.09)".into(),
            sidebar_hover: "#e6ecf4".into(),
            sidebar_active_bg: "rgba(37,99,235,0.11)".into(),
            sidebar_active_text: "#1d4ed8".into(),
            sidebar_card_bg: "#ffffff".into(),
            sidebar_card_border: "rgba(15,23,42,0.09)".into(),
            success: "#047857".into(),
            success_soft: "rgba(4,120,87,0.10)".into(),
            success_text: "#04704f".into(),
            warning: "#b45309".into(),
            warning_soft: "rgba(180,83,9,0.10)".into(),
            warning_text: "#92400e".into(),
            danger: "#dc2626".into(),
            danger_soft: "rgba(220,38,38,0.10)".into(),
            danger_text: "#b91c1c".into(),
            shadow_color: "rgba(15,23,42,0.04)".into(),
            mark_fg: Some("#ffffff".into()),
            mark_bg: Some("#2563eb".into()),
            mark_border: Some("transparent".into()),
            on_danger: Some("#ffffff".into()),
            on_success: Some("#ffffff".into()),
            sidebar_warning: Some("#92400e".into()),
            sidebar_dot_on: Some("#047857".into()),
            dwm_caption: [248, 250, 252],
            dwm_border: [203, 213, 225],
        },
        dark: ThemeModeColors {
            bg_app: "#12141a".into(),
            bg_sidebar: "#161921".into(),
            bg_surface: "#1c1f28".into(),
            bg_elevated: "#242834".into(),
            bg_field: "#14171f".into(),
            border_subtle: "rgba(255,255,255,0.08)".into(),
            border_strong: "rgba(255,255,255,0.16)".into(),
            text_primary: "#f3f4f6".into(),
            text_secondary: "#9ca3af".into(),
            text_muted: "#8b93a5".into(),
            accent: "#2563eb".into(),
            accent_hover: "#2d6df0".into(),
            accent_active: "#1d4ed8".into(),
            on_accent: "#ffffff".into(),
            accent_soft: "rgba(37,99,235,0.16)".into(),
            accent_text: "#93c5fd".into(),
            spark: "#34d399".into(),
            spark_on: "#0f172a".into(),
            sidebar_text: "#f3f4f6".into(),
            sidebar_muted: "#9ca3af".into(),
            sidebar_border: "rgba(255,255,255,0.08)".into(),
            sidebar_hover: "#242834".into(),
            sidebar_active_bg: "rgba(37,99,235,0.18)".into(),
            sidebar_active_text: "#93c5fd".into(),
            sidebar_card_bg: "#1c1f28".into(),
            sidebar_card_border: "rgba(255,255,255,0.08)".into(),
            success: "#34d399".into(),
            success_soft: "rgba(52,211,153,0.14)".into(),
            success_text: "#34d399".into(),
            warning: "#fbbf24".into(),
            warning_soft: "rgba(251,191,36,0.14)".into(),
            warning_text: "#fbbf24".into(),
            danger: "#f87171".into(),
            danger_soft: "rgba(248,113,113,0.14)".into(),
            danger_text: "#f87171".into(),
            shadow_color: "rgba(0,0,0,0.18)".into(),
            mark_fg: Some("#ffffff".into()),
            mark_bg: Some("#2563eb".into()),
            mark_border: Some("transparent".into()),
            on_danger: Some("#0f172a".into()),
            on_success: Some("#0f172a".into()),
            sidebar_warning: Some("#fbbf24".into()),
            sidebar_dot_on: Some("#34d399".into()),
            dwm_caption: [18, 20, 26],
            dwm_border: [52, 58, 74],
        },
        hud_light: HudRgbPalette {
            dark_mode: false,
            surface: [250, 251, 253],
            border: [203, 213, 225],
            divider: [226, 232, 240],
            text_primary: [15, 23, 42],
            text_muted: [71, 85, 105],
            accent: [37, 99, 235],
            accent_hover: [29, 78, 216],
            accent_pressed: [30, 64, 175],
            on_accent: [255, 255, 255],
            pod_bg: [238, 242, 248],
            pod_btn_hover: [222, 229, 240],
            pod_btn_pressed: [203, 213, 225],
            pod_btn_fg: [30, 41, 59],
            pod_btn_hover_fg: [15, 23, 42],
            pod_btn_disabled_text: [82, 92, 108],
            active_tint_bg: [37, 99, 235],
            active_tint_hover: [29, 78, 216],
            active_tint_fg: [255, 255, 255],
            think_on_bg: [29, 78, 216],
            think_on_hover: [30, 64, 175],
            think_on_fg: [255, 255, 255],
            close_hover_bg: [185, 28, 28],
            close_hover_fg: [255, 255, 255],
            scroll_thumb: [180, 190, 204],
            scroll_thumb_hover: [37, 99, 235],
            status_ready: [4, 120, 87],
            status_loading: [37, 99, 235],
            status_thinking: [180, 83, 9],
            status_error: [185, 28, 28],
        },
        hud_dark: HudRgbPalette {
            dark_mode: true,
            surface: [28, 31, 40],
            border: [62, 68, 86],
            divider: [48, 53, 68],
            text_primary: [243, 244, 246],
            text_muted: [156, 163, 175],
            accent: [37, 99, 235],
            accent_hover: [42, 104, 235],
            accent_pressed: [29, 78, 216],
            on_accent: [255, 255, 255],
            pod_bg: [36, 40, 52],
            pod_btn_hover: [52, 58, 74],
            pod_btn_pressed: [68, 75, 96],
            pod_btn_fg: [226, 232, 240],
            pod_btn_hover_fg: [255, 255, 255],
            pod_btn_disabled_text: [152, 160, 176],
            active_tint_bg: [37, 99, 235],
            active_tint_hover: [42, 104, 235],
            active_tint_fg: [255, 255, 255],
            think_on_bg: [52, 211, 153],
            think_on_hover: [110, 231, 183],
            think_on_fg: [15, 23, 42],
            close_hover_bg: [127, 29, 29],
            close_hover_fg: [254, 202, 202],
            scroll_thumb: [78, 86, 108],
            scroll_thumb_hover: [147, 197, 253],
            status_ready: [52, 211, 153],
            status_loading: [147, 197, 253],
            status_thinking: [251, 191, 36],
            status_error: [248, 113, 113],
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn luminance(rgb: [u8; 3]) -> f32 {
        let linear = rgb.map(|channel| {
            let srgb = f32::from(channel) / 255.0;
            if srgb <= 0.04045 {
                srgb / 12.92
            } else {
                ((srgb + 0.055) / 1.055).powf(2.4)
            }
        });
        0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2]
    }

    fn contrast(a: [u8; 3], b: [u8; 3]) -> f32 {
        let (l1, l2) = (luminance(a), luminance(b));
        (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05)
    }

    fn assert_contrast(label: &str, fg: [u8; 3], bg: [u8; 3]) {
        let ratio = contrast(fg, bg);
        assert!(
            ratio >= 4.5,
            "{label} contrast {ratio:.2} < 4.5 ({fg:?} vs {bg:?})"
        );
    }

    #[test]
    fn builtin_themes_satisfy_wcag_aa_contrast_in_light_and_dark() {
        for def in builtin_themes() {
            for (mode, colors) in [("light", &def.light), ("dark", &def.dark)] {
                let bg_app = parse_hex_rgb(&colors.bg_app).unwrap();
                let bg_surface = parse_hex_rgb(&colors.bg_surface).unwrap();
                let bg_elevated = parse_hex_rgb(&colors.bg_elevated).unwrap();
                let bg_sidebar = parse_hex_rgb(&colors.bg_sidebar).unwrap();
                let text_primary = parse_hex_rgb(&colors.text_primary).unwrap();
                let text_secondary = parse_hex_rgb(&colors.text_secondary).unwrap();
                let text_muted = parse_hex_rgb(&colors.text_muted).unwrap();
                let accent = parse_hex_rgb(&colors.accent).unwrap();
                let accent_hover = parse_hex_rgb(&colors.accent_hover).unwrap();
                let on_accent = parse_hex_rgb(&colors.on_accent).unwrap();
                let accent_text = parse_hex_rgb(&colors.accent_text).unwrap();
                let sidebar_text = parse_hex_rgb(&colors.sidebar_text).unwrap();
                let sidebar_muted = parse_hex_rgb(&colors.sidebar_muted).unwrap();
                let sidebar_card_bg = parse_hex_rgb(&colors.sidebar_card_bg).unwrap();
                let spark = parse_hex_rgb(&colors.spark).unwrap();
                let spark_on = parse_hex_rgb(&colors.spark_on).unwrap();

                assert_contrast(
                    &format!("{}:{mode}:text_primary/app", def.id),
                    text_primary,
                    bg_app,
                );
                assert_contrast(
                    &format!("{}:{mode}:text_primary/surface", def.id),
                    text_primary,
                    bg_surface,
                );
                assert_contrast(
                    &format!("{}:{mode}:text_secondary/surface", def.id),
                    text_secondary,
                    bg_surface,
                );
                assert_contrast(
                    &format!("{}:{mode}:text_muted/elevated", def.id),
                    text_muted,
                    bg_elevated,
                );
                assert_contrast(
                    &format!("{}:{mode}:on_accent/accent", def.id),
                    on_accent,
                    accent,
                );
                assert_contrast(
                    &format!("{}:{mode}:on_accent/accent_hover", def.id),
                    on_accent,
                    accent_hover,
                );
                assert_contrast(
                    &format!("{}:{mode}:accent_text/elevated", def.id),
                    accent_text,
                    bg_elevated,
                );
                assert_contrast(
                    &format!("{}:{mode}:sidebar_text/sidebar", def.id),
                    sidebar_text,
                    bg_sidebar,
                );
                assert_contrast(
                    &format!("{}:{mode}:sidebar_muted/card", def.id),
                    sidebar_muted,
                    sidebar_card_bg,
                );
                assert_contrast(
                    &format!("{}:{mode}:spark_on/spark", def.id),
                    spark_on,
                    spark,
                );
                let mark_fg = parse_hex_rgb(colors.resolved_mark_fg()).unwrap();
                let mark_bg = parse_hex_rgb(colors.resolved_mark_bg()).unwrap();
                assert_contrast(
                    &format!("{}:{mode}:mark_fg/mark_bg", def.id),
                    mark_fg,
                    mark_bg,
                );
                let danger = parse_hex_rgb(&colors.danger).unwrap();
                let on_danger = parse_hex_rgb(colors.resolved_on_danger()).unwrap();
                assert_contrast(
                    &format!("{}:{mode}:on_danger/danger", def.id),
                    on_danger,
                    danger,
                );
                let success = parse_hex_rgb(&colors.success).unwrap();
                let on_success = parse_hex_rgb(colors.resolved_on_success()).unwrap();
                assert_contrast(
                    &format!("{}:{mode}:on_success/success", def.id),
                    on_success,
                    success,
                );
                let sidebar_warning = parse_hex_rgb(colors.resolved_sidebar_warning()).unwrap();
                assert_contrast(
                    &format!("{}:{mode}:sidebar_warning/sidebar_card", def.id),
                    sidebar_warning,
                    sidebar_card_bg,
                );
                let sidebar_dot_on = parse_hex_rgb(colors.resolved_sidebar_dot_on()).unwrap();
                assert_contrast(
                    &format!("{}:{mode}:sidebar_dot_on/sidebar_card", def.id),
                    sidebar_dot_on,
                    sidebar_card_bg,
                );
                let success_text = parse_hex_rgb(&colors.success_text).unwrap();
                let warning_text = parse_hex_rgb(&colors.warning_text).unwrap();
                let danger_text = parse_hex_rgb(&colors.danger_text).unwrap();
                for (name, fg) in [
                    ("success_text", success_text),
                    ("warning_text", warning_text),
                    ("danger_text", danger_text),
                ] {
                    assert_contrast(
                        &format!("{}:{mode}:{name}/surface", def.id),
                        fg,
                        bg_surface,
                    );
                    assert_contrast(
                        &format!("{}:{mode}:{name}/elevated", def.id),
                        fg,
                        bg_elevated,
                    );
                }
                if let Some(active_bg) = parse_hex_rgb(&colors.sidebar_active_bg) {
                    let active_fg = parse_hex_rgb(&colors.sidebar_active_text).unwrap();
                    assert_contrast(
                        &format!("{}:{mode}:sidebar_active", def.id),
                        active_fg,
                        active_bg,
                    );
                }
            }

            for (mode, p) in [("hud_light", &def.hud_light), ("hud_dark", &def.hud_dark)] {
                assert_contrast(
                    &format!("{}:{mode}:text_primary", def.id),
                    p.text_primary,
                    p.surface,
                );
                assert_contrast(
                    &format!("{}:{mode}:text_muted", def.id),
                    p.text_muted,
                    p.surface,
                );
                assert_contrast(
                    &format!("{}:{mode}:on_accent", def.id),
                    p.on_accent,
                    p.accent,
                );
                assert_contrast(
                    &format!("{}:{mode}:on_accent_hover", def.id),
                    p.on_accent,
                    p.accent_hover,
                );
                assert_contrast(
                    &format!("{}:{mode}:on_accent_pressed", def.id),
                    p.on_accent,
                    p.accent_pressed,
                );
                assert_contrast(&format!("{}:{mode}:pod_fg", def.id), p.pod_btn_fg, p.pod_bg);
                assert_contrast(
                    &format!("{}:{mode}:pod_hover", def.id),
                    p.pod_btn_hover_fg,
                    p.pod_btn_hover,
                );
                assert_contrast(
                    &format!("{}:{mode}:pod_disabled", def.id),
                    p.pod_btn_disabled_text,
                    p.pod_bg,
                );
                assert_contrast(
                    &format!("{}:{mode}:think_on", def.id),
                    p.think_on_fg,
                    p.think_on_bg,
                );
                assert_contrast(
                    &format!("{}:{mode}:active_tint", def.id),
                    p.active_tint_fg,
                    p.active_tint_bg,
                );
                assert_contrast(
                    &format!("{}:{mode}:close_hover", def.id),
                    p.close_hover_fg,
                    p.close_hover_bg,
                );
            }
        }
    }

    #[test]
    fn external_json_theme_loads_cleanly_and_blocks_css_injection() -> anyhow::Result<()> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("typeriary-theme-test-{nanos}"));
        let themes_dir = dir.join("themes");
        fs::create_dir_all(&themes_dir)?;

        let mut custom = firefly_aster();
        custom.id = "mint_studio".into();
        custom.name = "薄荷工坊".into();
        custom.builtin = true; // Should be stripped to false on load.
        fs::write(
            themes_dir.join("mint_studio.json"),
            serde_json::to_vec_pretty(&custom)?,
        )?;

        let mut malicious = firefly_aster();
        malicious.id = "bad_theme".into();
        malicious.light.bg_app = "#ffffff; } body { background: url(http://evil)".into();
        fs::write(
            themes_dir.join("bad_theme.json"),
            serde_json::to_vec_pretty(&malicious)?,
        )?;

        let mut conflict = firefly_cockpit();
        conflict.name = "劫持默认主题".into();
        fs::write(
            themes_dir.join("conflict.json"),
            serde_json::to_vec_pretty(&conflict)?,
        )?;

        let registry = ThemeRegistry::load(&dir);
        let list = registry.public_list();
        assert_eq!(list.len(), 4);
        assert!(
            list.iter()
                .any(|item| item.id == "mint_studio" && !item.builtin)
        );
        assert!(!list.iter().any(|item| item.id == "bad_theme"));
        assert_eq!(registry.resolve("firefly_cockpit").name, "萤光撞色舱");

        let css = registry.render_custom_themes_css();
        assert!(css.contains(r#"html[data-ui-theme="mint_studio"]"#));
        assert!(!css.contains("evil"));

        let all_css = registry.render_all_themes_css();
        assert!(all_css.contains(r#":root,html[data-ui-theme="firefly_cockpit"]"#));
        assert!(all_css.contains(r#"html[data-ui-theme="firefly_aster"]"#));
        assert!(all_css.contains(r#"html[data-ui-theme="classic_fluent"]"#));
        assert!(all_css.contains(r#"html[data-ui-theme="mint_studio"]"#));
        assert!(all_css.contains("--mark-fg:"));
        assert!(all_css.contains("--mark-bg:"));
        assert!(all_css.contains("--mark-border:"));
        assert!(all_css.contains(r#".theme-card[data-preview-theme="firefly_cockpit"]"#));
        assert!(all_css.contains(r#".theme-swatch-dot[data-swatch-theme="classic_fluent"]"#));
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn render_all_themes_css_emits_mark_tokens_and_handles_omitted_mark_fields()
    -> anyhow::Result<()> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("typeriary-theme-mark-{nanos}"));
        let themes_dir = dir.join("themes");
        fs::create_dir_all(&themes_dir)?;

        let mut custom = firefly_aster();
        custom.id = "legacy_pack".into();
        custom.name = "旧版主题包".into();
        custom.light.mark_fg = None;
        custom.light.mark_bg = None;
        custom.light.mark_border = None;
        custom.dark.mark_fg = None;
        custom.dark.mark_bg = None;
        custom.dark.mark_border = None;
        fs::write(
            themes_dir.join("legacy_pack.json"),
            serde_json::to_vec_pretty(&custom)?,
        )?;

        let mut bad_mark = firefly_aster();
        bad_mark.id = "bad_mark".into();
        bad_mark.light.mark_fg = Some("#ffffff; } body { display:none".into());
        fs::write(
            themes_dir.join("bad_mark.json"),
            serde_json::to_vec_pretty(&bad_mark)?,
        )?;

        let registry = ThemeRegistry::load(&dir);
        assert!(registry.public_list().iter().any(|t| t.id == "legacy_pack"));
        assert!(!registry.public_list().iter().any(|t| t.id == "bad_mark"));

        let all_css = registry.render_all_themes_css();
        let legacy_rule = all_css
            .lines()
            .find(|line| line.starts_with(r#"html[data-ui-theme="legacy_pack"]"#))
            .expect("legacy_pack rule present");
        assert!(legacy_rule.contains("--mark-fg:#ffffff;"));
        assert!(legacy_rule.contains("--mark-bg:light-dark(#5e4cd8,#6452df);"));
        assert!(legacy_rule.contains("--mark-border:transparent;"));

        let cockpit_rule = all_css
            .lines()
            .find(|line| line.starts_with(r#":root,html[data-ui-theme="firefly_cockpit"]"#))
            .expect("firefly_cockpit rule present");
        assert!(cockpit_rule.contains("--mark-fg:#d4f542;"));
        assert!(cockpit_rule.contains("--mark-bg:light-dark(#211f33,#181826);"));

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
