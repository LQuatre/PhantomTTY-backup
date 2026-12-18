//! inal-ui: what every inalterm crate shares.
//!
//! - [`theme`]: the `Theme` global (palette, window material, HyperGlass flag, terminal colours, fonts, Zed override)
//! - [`settings`]: the `Settings` global (`%APPDATA%\inalterm\settings.toml`)
//! - [`look`]: rustyfiles' palette and settings, resolved; the watcher that keeps them live
//! - [`motion`]: springs, fades, the frame clock
//! - [`i18n`]: English and Turkish, `t!("text")`
//! - [`widgets`], [`icons`]: small shared pieces
//! - [`paths`]: inalterm's data folder

pub mod i18n;
mod i18n_tr;
mod i18n_zh;
pub mod icons;
pub mod look;
pub mod motion;
pub mod paths;
pub mod settings;
pub mod theme;
pub mod widgets;

pub use settings::Settings;
pub use theme::{Fonts, TerminalColors, Theme, ThemeOverride};
