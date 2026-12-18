//! The `Theme` global: the resolved look (rustyfiles' palette and material, inalterm's overrides), the terminal's
//! colours, the fonts, and an optional Zed theme laid over all of it.
//!
//! Read it with `Theme::get(cx)`. Anything that draws with it re-renders on change if it observes the global:
//! `cx.observe_global::<Theme>(|_, cx| cx.notify()).detach()` (views made with `cx.new` inside a window).
//! Every change goes through `Theme::update`-style setters here, which notify observers and repaint all windows.

use std::sync::Arc;

use gpui_kit::component::theme::{Theme as KitTheme, ThemeMode};
use gpui_kit::{App, BorrowAppContext as _, Font, FontFallbacks, FontFeatures, FontStyle, FontWeight, Global, Hsla, SharedString, WindowBackgroundAppearance};

use crate::look::watch::Update;
use crate::look::{Look, Palette, Sources, ThemePref, hex, kit, resolve};
use crate::settings::Settings;

/// The terminal's colours. `background` is opaque here; `Theme::terminal_background` gives it the alpha that lets the
/// window material (HyperGlass, Mica) show through.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerminalColors {
    pub foreground: Hsla,
    pub background: Hsla,
    /// Bold text when "bold is bright" is on, and the bright default foreground.
    pub bright_foreground: Hsla,
    pub dim_foreground: Hsla,
    pub cursor: Hsla,
    /// Text under a block cursor.
    pub cursor_text: Hsla,
    pub selection: Hsla,
    /// The 16 ANSI colours: 0..8 normal (black, red, green, yellow, blue, magenta, cyan, white), 8..16 bright.
    pub ansi: [Hsla; 16],
    /// The 8 dim (SGR 2) variants of the normal colours.
    pub dim: [Hsla; 8],
}

/// The names of the ANSI colours in order, as Zed's theme keys spell them (`terminal.ansi.<name>`).
pub const ANSI_NAMES: [&str; 8] = ["black", "red", "green", "yellow", "blue", "magenta", "cyan", "white"];

/// Relative luminance (WCAG) of a colour, 0..=1.
pub fn luminance(c: Hsla) -> f32 {
    let c = c.to_rgb();
    let lin = |v: f32| if v <= 0.040_45 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
    0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b)
}

fn mix(a: Hsla, b: Hsla, t: f32) -> Hsla {
    let (a, b) = (a.to_rgb(), b.to_rgb());
    let l = |x: f32, y: f32| x + (y - x) * t;
    gpui_kit::Rgba { r: l(a.r, b.r), g: l(a.g, b.g), b: l(a.b, b.b), a: l(a.a, b.a) }.into()
}

impl TerminalColors {
    /// inalterm's own terminal colours, made to sit on rustyfiles' palette: the accent is the cursor and the
    /// selection, the background follows dark, light or black.
    pub fn for_palette(p: &Palette) -> Self {
        let black_theme = Hsla { a: 1.0, ..p.window_bg } == hex(0x000000);
        let (fg, bg, ansi): (u32, u32, [u32; 16]) = if p.dark {
            (
                0xE4E7EC,
                if black_theme { 0x000000 } else { 0x15171C },
                [
                    0x2A2E37, 0xF2777A, 0x8FD694, 0xF5C26B, 0x6AAFFF, 0xC79BFF, 0x5ED3D1, 0xC9CED8, // normal
                    0x5B6170, 0xFF9497, 0xA9E7AD, 0xFFD68C, 0x93C5FF, 0xDABAFF, 0x86E5E3, 0xF4F6FA, // bright
                ],
            )
        } else {
            (
                0x24292F,
                0xFCFCFD,
                [
                    0x24292F, 0xC9363E, 0x1F8A4C, 0x9A6700, 0x0969DA, 0x8250DF, 0x0F7B8A, 0x6E7781, // normal
                    0x57606A, 0xE5484D, 0x2DA44E, 0xBF8700, 0x218BFF, 0xA475F9, 0x1AA3B3, 0x8C959F, // bright
                ],
            )
        };
        Self::from_parts(hex(fg), hex(bg), ansi.map(hex), p.accent)
    }

    /// Fills the derived colours (bright and dim foreground, dim ANSI, cursor text, selection) from the base ones.
    pub fn from_parts(foreground: Hsla, background: Hsla, ansi: [Hsla; 16], accent: Hsla) -> Self {
        let dim = std::array::from_fn(|i| mix(ansi[i], background, 0.35));
        let selection = Hsla { a: 0.30, ..accent };
        Self {
            foreground,
            background,
            bright_foreground: mix(foreground, if background.l < 0.5 { hex(0xFFFFFF) } else { hex(0x000000) }, 0.4),
            dim_foreground: mix(foreground, background, 0.35),
            cursor: accent,
            cursor_text: background,
            selection,
            ansi,
            dim,
        }
    }
}

/// Fonts. The terminal tries `mono_family`, then each of `mono_fallbacks`.
#[derive(Clone, Debug, PartialEq)]
pub struct Fonts {
    pub ui_family: SharedString,
    pub mono_family: SharedString,
    pub mono_fallbacks: Vec<String>,
    pub mono_size: f32,
    /// Line height as a multiple of `mono_size`.
    pub line_height: f32,
    pub ligatures: bool,
}

/// The alpha of `window_bg` and `content_bg` over HyperGlass for rustyfiles' "surface wash" (0..=100), as its
/// `theme::glass_washes`: 50 is dark 0.18 / 0.22, light 0.20 / 0.35; 0 no veil; 100 the strength made for Mica.
pub fn glass_washes(dark: bool, surface: u8) -> (f32, f32) {
    let ((w50, c50), (w100, c100)) = if dark { ((0.18, 0.22), (0.40, 0.45)) } else { ((0.20, 0.35), (0.30, 0.50)) };
    let v = f32::from(surface.min(100));
    let lerp = |a: f32, b: f32, t: f32| a * (1.0 - t) + b * t;
    if v <= 50.0 {
        let t = v / 50.0;
        (lerp(0.0, w50, t), lerp(0.0, c50, t))
    } else {
        let t = (v - 50.0) / 50.0;
        (lerp(w50, w100, t), lerp(c50, c100, t))
    }
}

/// The alpha of bars over HyperGlass (rustyfiles' `glass_bar_wash`): never thin, so bar text stays readable.
pub fn glass_bar_wash(surface: u8) -> f32 {
    0.40 + 0.30 * f32::from(surface.min(100)) / 100.0
}

/// The default UI font family. An app that does not embed it gets the system's fallback font.
pub const UI_FONT: &str = "Inal Sans";

impl Fonts {
    pub fn from_settings(s: &Settings) -> Self {
        let mut fallbacks: Vec<String> =
            ["Cascadia Mono", "Cascadia Code", "Consolas", "Courier New"].iter().map(|s| s.to_string()).collect();
        fallbacks.retain(|f| !f.eq_ignore_ascii_case(s.font_family.trim()));
        Self {
            // Inal Sans: Cal Sans UI (renamed), embedded by the app (main.rs)
            ui_family: if s.ui_font_family.trim().is_empty() {
                UI_FONT.into()
            } else {
                s.ui_font_family.trim().to_string().into()
            },
            mono_family: s.font_family.trim().to_string().into(),
            mono_fallbacks: fallbacks,
            mono_size: s.font_size,
            line_height: s.line_height,
            ligatures: s.font_ligatures,
        }
    }

    /// The terminal font at the given weight and style, with its fallbacks.
    pub fn mono(&self, weight: FontWeight, style: FontStyle) -> Font {
        // the setting moves every weight by the same step: normal text at the chosen weight, bold above it
        let weight = FontWeight((weight.0 + self.mono_weight - 400.).clamp(100., 900.));
        Font {
            family: self.mono_family.clone(),
            features: if self.ligatures { FontFeatures::default() } else { FontFeatures::disable_ligatures() },
            fallbacks: Some(FontFallbacks::from_fonts(self.mono_fallbacks.clone())),
            weight,
            style,
        }
    }
}

/// A theme from outside (a Zed theme) laid over rustyfiles' look. Built by inal-zed.
#[derive(Clone, Debug, PartialEq)]
pub struct ThemeOverride {
    pub name: SharedString,
    /// The theme is a dark one: the palette under it is the dark one (rustyfiles' black stays black).
    pub dark: bool,
    /// Palette colours by their key (`Palette::field_mut`: "window_bg", "text", "accent", ...). Keep surfaces
    /// translucent where the window material should show (window_bg, content_bg, sidebar_bg).
    pub ui: Vec<(String, Hsla)>,
    /// The terminal's colours; `None` derives them from the palette.
    pub terminal: Option<TerminalColors>,
}

pub struct Theme {
    /// The resolved look: palette, stock material, whether HyperGlass is wanted, animations setting.
    pub look: Look,
    pub terminal: TerminalColors,
    pub fonts: Fonts,
    /// The applied Zed theme, if any.
    pub zed: Option<Arc<ThemeOverride>>,
    /// What the look watcher read last.
    pub sources: Sources,
    pub system_dark: bool,
    /// Windows' "Animation effects" is off.
    pub reduce_motion: bool,
    /// HyperGlass is running behind the main window (set by the app): surfaces get thinner.
    pub glass_shown: bool,
    terminal_opacity: f32,
}

impl Global for Theme {}

impl Theme {
    fn build(sources: Sources, settings: &Settings, system_dark: bool, reduce_motion: bool) -> Self {
        let mut t = Theme {
            look: resolve(&sources, &Default::default(), system_dark),
            terminal: TerminalColors::for_palette(&Palette::dark(None)),
            fonts: Fonts::from_settings(settings),
            zed: None,
            sources,
            system_dark,
            reduce_motion,
            glass_shown: false,
            terminal_opacity: settings.terminal_opacity,
        };
        t.recompute(settings);
        t
    }

    fn recompute(&mut self, settings: &Settings) {
        let mut o = settings.overrides();
        let black = o.theme.unwrap_or(self.sources.rf.theme) == ThemePref::Black;
        if let Some(z) = &self.zed
            && !black
        {
            o.theme = Some(if z.dark { ThemePref::Dark } else { ThemePref::Light });
        }
        let mut look = resolve(&self.sources, &o, self.system_dark);
        if let Some(z) = &self.zed {
            for (k, c) in &z.ui {
                if let Some(slot) = look.palette.field_mut(k) {
                    *slot = *c;
                }
            }
            if look.material == WindowBackgroundAppearance::Opaque {
                look.palette.window_bg.a = 1.0;
            }
        }
        let accent = settings.accent_color().map(hex);
        if let Some(a) = accent {
            let p = &mut look.palette;
            p.accent = a;
            p.selection_border = Hsla { a: 0.55, ..a };
            p.accent_text = if luminance(a) > 0.55 { Hsla { a: 0.9, ..hex(0x000000) } } else { hex(0xFFFFFF) };
        }
        self.terminal = self
            .zed
            .as_ref()
            .and_then(|z| z.terminal)
            .unwrap_or_else(|| TerminalColors::for_palette(&look.palette));
        if let Some(a) = accent {
            self.terminal.cursor = a;
            self.terminal.selection = Hsla { a: 0.30, ..a };
        }
        let surface = settings.own_tint().unwrap_or(self.sources.rf.hg[4]);
        let p = &mut look.palette;
        if self.glass_shown {
            // Over HyperGlass the washes are the veil, at rustyfiles' strength (its HyperGlass "surface wash" default,
            // or inalterm's own tint): the strength made for Mica would hide most of the live screen. Bars stay
            // readable. Black takes a deeper veil of black.
            let (w, c) = glass_washes(p.dark, surface);
            let (w, c) = if black { ((w * 2.4).min(0.92), (c * 1.8).min(0.92)) } else { (w, c) };
            p.window_bg.a = w;
            p.content_bg.a = c;
            p.sidebar_bg.a = 0.0;
            p.titlebar_bg.a = 0.0;
            p.bar_bg = Hsla { a: glass_bar_wash(surface), ..p.card_bg };
        } else if let Some(t) = settings.own_tint()
            && look.material != WindowBackgroundAppearance::Opaque
        {
            // Mica and Acrylic: the tint scales the washes, 50 leaving them as they are
            let k = f32::from(t) / 50.0;
            p.window_bg.a = (p.window_bg.a * k).clamp(0.0, 0.95);
            p.content_bg.a = (p.content_bg.a * k).clamp(0.0, 0.95);
        }
        self.look = look;
        self.fonts = Fonts::from_settings(settings);
        self.terminal_opacity = settings.terminal_opacity;
    }

    pub fn get(cx: &App) -> &Theme {
        cx.global::<Theme>()
    }

    pub fn palette(&self) -> &Palette {
        &self.look.palette
    }

    /// Whether things may move (rustyfiles' or inalterm's Animations setting; "system" asks Windows).
    pub fn animate(&self) -> bool {
        self.look.animate(self.reduce_motion)
    }

    /// The material the main window should have now: transparent while HyperGlass runs behind it.
    pub fn material(&self) -> WindowBackgroundAppearance {
        if self.glass_shown { WindowBackgroundAppearance::Transparent } else { self.look.material }
    }

    /// Whether something shows through the window (glass or a system material).
    pub fn see_through(&self) -> bool {
        self.material() != WindowBackgroundAppearance::Opaque
    }

    /// The terminal's background as painted: see-through over HyperGlass and Mica (the `terminal_opacity` setting),
    /// opaque on an opaque window.
    pub fn terminal_background(&self) -> Hsla {
        let a = if self.glass_shown {
            // one thin veil over the window's wash, as rustyfiles' content area; the setting scales it (0.72 = default)
            (self.look.palette.content_bg.a * self.terminal_opacity / 0.72).clamp(0.0, 1.0)
        } else if self.see_through() {
            self.terminal_opacity
        } else {
            1.0
        };
        Hsla { a, ..self.terminal.background }
    }

    /// Lays a Zed theme over the look (`None` goes back to rustyfiles' look). Observers of the global are told.
    pub fn set_override(o: Option<ThemeOverride>, cx: &mut App) {
        Self::change(cx, |t| t.zed = o.map(Arc::new));
    }

    /// The look watcher read something new.
    pub fn set_sources(sources: Sources, cx: &mut App) {
        if cx.global::<Theme>().sources == sources {
            return;
        }
        Self::change(cx, |t| t.sources = sources);
    }

    /// Windows switched between light and dark.
    pub fn set_system_dark(dark: bool, cx: &mut App) {
        if cx.global::<Theme>().system_dark == dark {
            return;
        }
        Self::change(cx, |t| t.system_dark = dark);
    }

    /// The app reports whether HyperGlass is running behind the main window.
    pub fn set_glass_shown(shown: bool, cx: &mut App) {
        if cx.global::<Theme>().glass_shown == shown {
            return;
        }
        Self::change(cx, |t| t.glass_shown = shown);
    }

    /// Re-resolves after `f`, puts the colours on gpui-kit's components and repaints every window.
    fn change(cx: &mut App, f: impl FnOnce(&mut Theme)) {
        let settings = cx.global::<Settings>().clone();
        let reduce_motion = cx.reduce_motion();
        cx.update_global::<Theme, _>(|t, _| {
            f(t);
            t.reduce_motion = reduce_motion;
            t.recompute(&settings);
        });
        apply_kit(cx);
        cx.refresh_windows();
    }
}

/// Puts the theme on gpui-kit's components (inputs, menus, dialogs) and their fonts.
pub fn apply_kit(cx: &mut App) {
    let (look, fonts) = {
        let t = cx.global::<Theme>();
        (t.look, t.fonts.clone())
    };
    let mode = if look.palette.dark { ThemeMode::Dark } else { ThemeMode::Light };
    if KitTheme::global(cx).mode != mode {
        // switching the mode loads gpui-kit's registered theme for it, so the colours go on in a second step
        KitTheme::change(mode, None, cx);
    }
    // Through `update`, not `global_mut`: the kit keeps every colour twice (colors and tokens) and its Root paints the
    // window from the tokens. An edit through `global_mut` left the registered theme's opaque background there, over
    // HyperGlass and Mica.
    KitTheme::update(cx, |kit| {
        kit.font_family = fonts.ui_family.clone();
        kit.mono_font_family = fonts.mono_family.clone();
        kit::apply_to_kit(&look, &mut kit.colors);
    });
}

/// Sets up the `Settings` and `Theme` globals from a first reading of the sources (`look::watch::read_now`), and keeps
/// the theme in step with the settings. Call once, after `gpui_kit::init`.
pub fn init(first: &Update, system_dark: bool, cx: &mut App) {
    let reduce_motion = cx.reduce_motion();
    cx.set_global(first.settings.clone());
    cx.set_global(Theme::build(first.sources.clone(), &first.settings, system_dark, reduce_motion));
    apply_kit(cx);
    cx.observe_global::<Settings>(|cx| Theme::change(cx, |_| {})).detach();
}

/// Applies a new reading of the watcher: inalterm's settings first (the theme follows them), then the sources.
pub fn apply_update(update: Update, cx: &mut App) {
    if cx.global::<Settings>() != &update.settings {
        cx.set_global(update.settings);
    }
    Theme::set_sources(update.sources, cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derived_terminal_colours() {
        let t = TerminalColors::for_palette(&Palette::dark(None));
        assert_eq!(t.cursor, Palette::dark(None).accent);
        assert!((t.selection.a - 0.30).abs() < 1e-6);
        assert_eq!(t.ansi.len(), 16);
        // a dim colour lies between the colour and the background
        assert!(t.dim[1].to_rgb().r < t.ansi[1].to_rgb().r);
    }

    #[test]
    fn black_theme_terminal_is_black() {
        let t = TerminalColors::for_palette(&Palette::black(None));
        assert_eq!(t.background, hex(0x000000));
    }

    #[test]
    fn fallbacks_skip_the_chosen_font() {
        let f = Fonts::from_settings(&Settings { font_family: "Consolas".into(), ..Default::default() });
        assert_eq!(f.mono_family.as_ref(), "Consolas");
        assert!(!f.mono_fallbacks.iter().any(|x| x == "Consolas"));
        assert_eq!(f.mono_fallbacks[0], "Cascadia Mono");
    }

    #[test]
    fn terminal_background_is_see_through_only_over_a_material() {
        let mut t = Theme::build(Sources { mica_supported: true, ..Default::default() }, &Settings::default(), true, false);
        assert!(t.terminal_background().a < 1.0);
        t.sources.mica_supported = false;
        t.recompute(&Settings::default());
        assert_eq!(t.terminal_background().a, 1.0);
    }

    #[test]
    fn black_over_hyperglass_is_a_black_veil() {
        let settings = Settings { theme: "black".into(), backdrop: "glass".into(), ..Default::default() };
        let mut t = Theme::build(Sources { mica_supported: true, ..Default::default() }, &settings, true, false);
        assert!(t.look.glass);
        t.glass_shown = true;
        t.recompute(&settings);
        let w = t.look.palette.window_bg;
        assert!(w.l < 0.001 && w.a > 0.0 && w.a < 0.95, "{w:?}");
        assert!(t.terminal_background().a < 1.0);
        assert!(t.terminal.background.l < 0.001);
    }

    #[test]
    fn own_accent_and_tint() {
        let settings = Settings { accent: "#FF0000".into(), tint: 0, backdrop: "mica".into(), ..Default::default() };
        let t = Theme::build(Sources { mica_supported: true, ..Default::default() }, &settings, true, false);
        assert_eq!(t.look.palette.accent, hex(0xFF0000));
        assert_eq!(t.terminal.cursor, hex(0xFF0000));
        assert_eq!(t.look.palette.window_bg.a, 0.0);
    }

    #[test]
    fn a_zed_override_sets_mode_and_colours() {
        let mut t = Theme::build(Sources { mica_supported: true, ..Default::default() }, &Settings::default(), true, false);
        t.zed = Some(Arc::new(ThemeOverride {
            name: "One Light".into(),
            dark: false,
            ui: vec![("accent".into(), hex(0x123456))],
            terminal: None,
        }));
        t.recompute(&Settings::default());
        assert!(!t.look.palette.dark);
        assert_eq!(t.look.palette.accent, hex(0x123456));
        assert_eq!(t.terminal.cursor, hex(0x123456));
    }
}
