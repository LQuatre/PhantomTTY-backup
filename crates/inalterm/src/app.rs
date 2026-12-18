//! The main window's view: title bar, file tree sidebar, the pane group of terminals and pages, status bar, the
//! command palette and the new-tab menu; the window's material (HyperGlass, Mica, opaque) and the app's actions.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::TitleBar;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use inal_panes::{PaneGroup, PaneGroupEvent, PaneItem, SplitDirection};
use inal_term::{ShellProfile, SpawnOptions, TerminalEvent, TerminalView};
use inal_tree::{FileTree, FileTreeEvent, IconProvider};
use inal_ui::icons::{IconName, icon, names};
use inal_ui::motion::{Clock, Motion, Spring, springs};
use inal_ui::widgets::{divider_v, icon_button};
use inal_ui::{Settings, Theme, t};
use inal_zed::{ExtensionsPage, IconTheme, ZedStore};

use crate::glass::{Glass, Poll};
use crate::items::{PageItem, Saved, TermHost, TerminalItem, parse_key, typed_paths};
use crate::keys::{self, hints};
use crate::palette::{Cmd, Mode, Palette, PaletteEvent, Row};
use crate::settings_page::{SettingsEvent, SettingsPage};
use crate::shells;
use crate::state::{self, State};

const SIDEBAR_MIN: f32 = 160.;
const SIDEBAR_MAX: f32 = 560.;
const STATUS_HEIGHT: f32 = 24.;
const MENU_W: f32 = 268.;
const MENU_OPEN: Spring = Spring::new(28.0, 0.78);

/// A terminal of this window: the host the pane shows and the terminal inside it.
struct Term {
    host: WeakEntity<TermHost>,
    term: WeakEntity<TerminalView>,
}

/// The new-tab menu (the shells), open below the title bar's "+" or where a tab bar's arrow was clicked.
struct ShellMenu {
    at: Point<Pixels>,
    opened: f64,
    appear: Motion,
    closing: bool,
}

pub struct Workspace {
    panes: Entity<PaneGroup>,
    tree: Entity<FileTree>,
    terms: Vec<Term>,
    /// The terminal last active (what the title bar, status bar and file tree follow while a page is active).
    current: Option<WeakEntity<TerminalView>>,
    settings_page: WeakEntity<SettingsPage>,
    extensions_page: WeakEntity<ExtensionsPage>,
    palette: Option<Entity<Palette>>,
    /// Where the keyboard was before the palette opened.
    palette_return: Option<FocusHandle>,
    menu: Option<ShellMenu>,
    /// The title bar's chevron, for placing the menu under it.
    chevron_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    chevron_turn: Motion,
    logo_turn: Motion,
    icon_theme: Option<Arc<IconTheme>>,
    state: State,
    clock: Clock,
    sidebar: Motion,
    resizing_sidebar: bool,
    glass: Glass,
    /// The backdrop last put on the window: (HyperGlass wanted, material).
    applied: Option<(bool, WindowBackgroundAppearance)>,
    /// The window title last set, and whether its Claude Code star is being animated.
    title_shown: String,
    title_animating: bool,
    /// The HyperGlass look last handed to the engine (rustyfiles' hg_* settings).
    glass_look: Option<([u8; 5], bool)>,
    /// When the taskbar button was last flashed for a terminal (at most every few seconds).
    last_flash: Option<Instant>,
    save_task: Option<Task<()>>,
    focus_handle: FocusHandle,
    _subs: Vec<Subscription>,
}

/// The logo's mark and its wordmark (served by main.rs' asset source), drawn in the text colour.
pub const LOGO_ICON: &str = "inalterm/icon.svg";
pub const LOGO_WORDMARK: &str = "inalterm/wordmark.svg";

/// Zed icon themes in the file tree: the theme's own SVG files, drawn in their colours.
struct ZedIcons(Arc<IconTheme>);

impl IconProvider for ZedIcons {
    fn icon(&self, path: &Path, is_dir: bool, expanded: bool) -> Option<SharedString> {
        self.0.icon_for(path, is_dir, expanded).map(|p| SharedString::from(p.to_string_lossy().into_owned()))
    }
}

/// What a new window starts with.
pub enum Start {
    /// A terminal in this folder (rustyfiles' "open in inalterm", a second window).
    Folder(Option<PathBuf>),
    /// The saved layout, else a terminal in the home folder.
    Restore,
    /// A window a restart handed over: its place and its layout (terminals take their sessions over).
    Layout { layout: inal_panes::SerializedLayout, window: Option<state::SavedWindow> },
}

impl Workspace {
    pub fn new(start: Start, state: State, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let home = home();
        let (cwd, layout) = match start {
            Start::Folder(cwd) => (cwd.filter(|p| p.is_dir()), None),
            Start::Restore => (None, state.layout.clone()),
            Start::Layout { layout, .. } => (None, Some(layout)),
        };

        // the panes: the saved layout when there is one, else one terminal
        let made: Rc<std::cell::RefCell<Vec<Made>>> = Rc::default();
        let panes = {
            let made = made.clone();
            let first_cwd = cwd.clone().unwrap_or_else(|| home.clone());
            cx.new(|cx| {
                let restored = layout.as_ref().and_then(|l| {
                    PaneGroup::from_layout(l, |key, window, cx| make_saved(key, &made, window, cx), window, cx)
                });
                restored.unwrap_or_else(|| {
                    let (item, m) = make_terminal(SpawnOptions { cwd: Some(first_cwd), ..Default::default() }, window, cx);
                    made.borrow_mut().push(m);
                    PaneGroup::new(item, window, cx)
                })
            })
        };
        let root = cwd.unwrap_or_else(|| {
            // the tree starts where the active terminal is
            panes.read(cx).active_item().and_then(|i| {
                made.borrow().iter().find_map(|m| match m {
                    Made::Term(h, t) if h.entity_id() == i.view().entity_id() => t.read(cx).cwd(),
                    _ => None,
                })
            })
            .unwrap_or(home)
        });
        let tree = cx.new(|cx| FileTree::new(root, window, cx));

        let mut subs = Vec::new();
        subs.push(cx.subscribe_in(&panes, window, Self::on_panes));
        subs.push(cx.subscribe_in(&tree, window, Self::on_tree));
        // coming back to the window is looking at its active terminal
        subs.push(cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active()
                && let Some(t) = this.active_terminal(cx)
            {
                t.update(cx, |t, cx| t.mark_seen(cx));
            }
        }));
        subs.push(cx.observe_global_in::<Theme>(window, |this, window, cx| {
            this.sync_backdrop(window, cx);
            cx.notify();
        }));
        subs.push(cx.observe_global_in::<ZedStore>(window, |this, _, cx| {
            this.sync_icon_theme(cx);
            cx.notify();
        }));
        subs.push(cx.observe_global::<shells::Shells>(|_, cx| cx.notify()));
        subs.push(cx.observe_window_appearance(window, |_, window, cx| {
            Theme::set_system_dark(inal_ui::look::is_dark(window.appearance()), cx);
        }));

        let weak = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            if let Some(ws) = weak.upgrade() {
                ws.update(cx, |ws, cx| {
                    ws.save_state(window, cx);
                    // while the window still has its handle (detaching later works on a destroyed window)
                    ws.glass.stop();
                });
            }
            true
        });

        // the tree starts closed unless Settings says otherwise; its width is remembered
        let mut state = state;
        state.sidebar_open = Settings::get(cx).show_file_tree;
        let open = if state.sidebar_open { state.sidebar_width } else { 0. };
        let mut this = Self {
            panes,
            tree,
            terms: Vec::new(),
            current: None,
            settings_page: WeakEntity::new_invalid(),
            extensions_page: WeakEntity::new_invalid(),
            palette: None,
            palette_return: None,
            menu: None,
            chevron_bounds: Rc::default(),
            chevron_turn: Motion::at(springs::LIVELY, 0.),
            logo_turn: Motion::at(springs::BOUNCY, if state.sidebar_open { 1. } else { 0. }),
            icon_theme: None,
            state,
            clock: Clock::new(),
            sidebar: Motion::at(springs::LIVELY, open),
            resizing_sidebar: false,
            glass: Glass::default(),
            applied: None,
            title_shown: String::new(),
            title_animating: false,
            glass_look: None,
            last_flash: None,
            save_task: None,
            focus_handle: cx.focus_handle(),
            _subs: subs,
        };
        for m in made.borrow_mut().drain(..) {
            this.adopt(m, window, cx);
        }
        crate::handoff::register(window.window_handle(), cx.weak_entity(), cx);
        this.sync_active(window, cx);
        this.sync_icon_theme(cx);
        this.sync_backdrop(window, cx);
        this.dev_open(window, cx);
        this
    }

    /// `INALTERM_OPEN=palette|themes|shells|menu|settings|extensions` opens that at start: a development aid for
    /// looking at a surface without clicking to it.
    ///
    /// `INALTERM_TYPE=<text>` types the text (`\r` for Enter) into the first terminal: for measuring a flood of output.
    fn dev_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Ok(text) = std::env::var("INALTERM_TYPE")
            && let Some(t) = self.active_terminal(cx)
        {
            let text = text.replace("\\r", "\r");
            let t = t.downgrade();
            // after the shell is up: a line editor starting (PSReadLine) drops what was typed before it
            cx.spawn(async move |_, cx| {
                cx.background_executor().timer(Duration::from_millis(2500)).await;
                let _ = t.update(cx, |t, cx| t.send_text(&text, cx));
            })
            .detach();
        }
        let Ok(what) = std::env::var("INALTERM_OPEN") else { return };
        let weak = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            let _ = weak.update(cx, |this, cx| match what.as_str() {
                "palette" => this.toggle_palette(Mode::Commands, window, cx),
                "themes" => this.toggle_palette(Mode::Themes, window, cx),
                "shells" => this.toggle_palette(Mode::Shells, window, cx),
                "menu" => this.open_menu(point(px(700.), px(40.)), cx),
                "settings" => this.open_settings(window, cx),
                "extensions" => this.open_extensions(window, cx),
                _ => {}
            });
        });
    }

    // ---- making items ----------------------------------------------------------------------------------------------

    /// Subscribes to an item made for this window.
    fn adopt(&mut self, made: Made, window: &mut Window, cx: &mut Context<Self>) {
        match made {
            Made::Term(host, term) => {
                cx.subscribe_in(&term, window, Self::on_terminal).detach();
                self.terms.push(Term { host: host.downgrade(), term: term.downgrade() });
            }
            Made::Settings(page) => {
                cx.subscribe_in(&page, window, |this, _, e: &SettingsEvent, window, cx| match e {
                    SettingsEvent::OpenExtensions => this.open_extensions(window, cx),
                })
                .detach();
                self.settings_page = page.downgrade();
            }
            Made::Extensions(page) => self.extensions_page = page.downgrade(),
        }
    }

    fn new_terminal(&mut self, shell: Option<ShellProfile>, cwd: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Box<dyn PaneItem> {
        let cwd = cwd.or_else(|| self.active_terminal(cx).and_then(|t| t.read(cx).cwd()));
        let (item, made) = make_terminal(SpawnOptions { shell, cwd, ..Default::default() }, window, cx);
        self.adopt(made, window, cx);
        item
    }

    fn open_terminal(&mut self, shell: Option<ShellProfile>, cwd: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let item = self.new_terminal(shell, cwd, window, cx);
        self.panes.update(cx, |p, cx| p.add_tab(item, window, cx));
    }

    fn open_shell(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let shell = shells::list(cx).iter().find(|s| s.id == id).cloned().or_else(|| inal_term::pick_shell(id));
        self.open_terminal(shell, None, window, cx);
    }

    fn open_wsl_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let wsl_id = shells::list(cx)
            .iter()
            .find(|s| s.id.eq_ignore_ascii_case("wsl:Ubuntu") || s.id.starts_with("wsl:Ubuntu"))
            .or_else(|| shells::list(cx).iter().find(|s| s.id.starts_with("wsl")))
            .map(|s| s.id.clone())
            .unwrap_or_else(|| "wsl:Ubuntu".into());
        self.open_shell(&wsl_id, window, cx);
    }

    fn cycle_visual_effect(&mut self, cx: &mut Context<Self>) {
        Settings::update(cx, |s| {
            s.visual_effect = match s.visual_effect.as_str() {
                "none" => "glow",
                "glow" => "crt",
                "crt" => "cyber",
                _ => "none",
            }
            .into();
        });
        cx.notify();
    }

    fn split(&mut self, dir: SplitDirection, window: &mut Window, cx: &mut Context<Self>) {
        // a split runs the same shell as the terminal it splits, in its folder
        let shell = self.active_terminal(cx).and_then(|t| t.read(cx).shell().cloned());
        let item = self.new_terminal(shell, None, window, cx);
        self.panes.update(cx, |p, cx| p.split(dir, item, window, cx));
    }

    /// Activates the tab showing `view`, if it is in this window.
    fn activate_view(&mut self, view: EntityId, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let found = {
            let panes = self.panes.read(cx);
            panes.panes().into_iter().find_map(|pane| {
                panes.pane_items(pane).iter().position(|(_, item)| item.view().entity_id() == view).map(|ix| (pane, ix))
            })
        };
        let Some((pane, ix)) = found else { return false };
        self.panes.update(cx, |p, cx| {
            p.activate_pane(pane, window, cx);
            p.activate_tab(ix, window, cx);
        });
        true
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(page) = self.settings_page.upgrade()
            && self.activate_view(page.entity_id(), window, cx)
        {
            return;
        }
        let (item, made) = make_settings(window, cx);
        self.adopt(made, window, cx);
        self.panes.update(cx, |p, cx| p.add_tab(item, window, cx));
    }

    fn open_extensions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(page) = self.extensions_page.upgrade()
            && self.activate_view(page.entity_id(), window, cx)
        {
            return;
        }
        let (item, made) = make_extensions(window, cx);
        self.adopt(made, window, cx);
        self.panes.update(cx, |p, cx| p.add_tab(item, window, cx));
    }

    // ---- what is active --------------------------------------------------------------------------------------------

    fn live_terms(&self) -> impl Iterator<Item = (Entity<TermHost>, Entity<TerminalView>)> + '_ {
        self.terms.iter().filter_map(|t| Some((t.host.upgrade()?, t.term.upgrade()?)))
    }

    /// The terminal in the active tab, else the one active last.
    fn active_terminal(&self, cx: &App) -> Option<Entity<TerminalView>> {
        let active = self.panes.read(cx).active_item().map(|i| i.view().entity_id());
        active
            .and_then(|id| self.live_terms().find(|(h, _)| h.entity_id() == id).map(|(_, t)| t))
            .or_else(|| self.current.as_ref().and_then(|w| w.upgrade()))
            .or_else(|| self.live_terms().last().map(|(_, t)| t))
    }

    /// Follows a change of the active tab: the file tree, the window's title.
    fn sync_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.terms.retain(|t| t.term.upgrade().is_some());
        let Some(term) = self.active_terminal(cx) else { return };
        let changed = self.current.as_ref().and_then(|w| w.upgrade()).is_none_or(|c| c != term);
        self.current = Some(term.downgrade());
        if changed && let Some(cwd) = term.read(cx).cwd() {
            self.tree.update(cx, |tree, cx| tree.follow_cwd(cwd, cx));
        }
        self.refresh_title(window, cx);
    }

    /// The window's title: the active terminal's, with Claude Code's star in front while it works (turning, as it does
    /// in a title on macOS) or waits for the user. Set only when it changes.
    fn refresh_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use inal_term::Activity;
        let Some(term) = self.active_terminal(cx) else { return };
        let t = term.read(cx);
        let activity = if t.is_claude() { t.activity() } else { None };
        let working = matches!(activity, Some(Activity::Working(_)));
        let mark = match activity {
            Some(Activity::Working(_)) => Some(inal_term::sparkle_now()),
            Some(Activity::Waiting) => Some("✳"),
            _ => None,
        };
        let admin = if crate::admin::elevated() { t!("Administrator: ") } else { "" };
        let title = match mark {
            Some(m) => format!("{m} {} — Phantom", t.title()),
            None => format!("{} — Phantom", t.title()),
        };
        if title != self.title_shown {
            window.set_window_title(&title);
            self.title_shown = title;
        }
        if working && !self.title_animating {
            self.title_animating = true;
            cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(inal_term::SPARKLE_STEP).await;
                    let go = this.update_in(cx, |ws, window, cx| {
                        // (title_animating stays set here, so refresh_title starts no second loop)
                        ws.refresh_title(window, cx);
                        let on = ws.active_terminal(cx).is_some_and(|t| {
                            let t = t.read(cx);
                            t.is_claude() && matches!(t.activity(), Some(inal_term::Activity::Working(_)))
                        });
                        ws.title_animating = on;
                        on
                    });
                    if !matches!(go, Ok(true)) {
                        break;
                    }
                }
            })
            .detach();
        }
    }

    fn on_panes(&mut self, _: &Entity<PaneGroup>, e: &PaneGroupEvent, window: &mut Window, cx: &mut Context<Self>) {
        match e {
            PaneGroupEvent::Empty => {
                self.save_state(window, cx);
                self.glass.stop();
                window.remove_window();
            }
            PaneGroupEvent::ActiveItemChanged => {
                self.sync_active(window, cx);
                cx.notify();
            }
            PaneGroupEvent::NewTabRequested { .. } => self.open_terminal(None, None, window, cx),
            PaneGroupEvent::NewTabMenu { position, .. } => self.open_menu(*position, cx),
            PaneGroupEvent::CloseRequested { pane, item } => {
                let (pane, item) = (*pane, *item);
                self.panes.update(cx, |p, cx| p.close_item(pane, item, true, window, cx));
            }
            PaneGroupEvent::LayoutChanged => self.save_soon(cx),
            PaneGroupEvent::RenameRequested => self.rename_tab(window, cx),
        }
    }

    fn on_tree(&mut self, _: &Entity<FileTree>, e: &FileTreeEvent, window: &mut Window, cx: &mut Context<Self>) {
        match e {
            FileTreeEvent::OpenFile(p) => self.open_file(p, cx),
            FileTreeEvent::OpenTerminalHere(p) => self.open_terminal(None, Some(p.clone()), window, cx),
            FileTreeEvent::InsertPath(p) => {
                if let Some(t) = self.active_terminal(cx) {
                    let text = typed_paths(&t, std::slice::from_ref(p), cx);
                    t.update(cx, |t, cx| t.send_text(&text, cx));
                    let handle = t.read(cx).focus_handle(cx);
                    handle.focus(window, cx);
                }
            }
        }
    }

    fn on_terminal(&mut self, term: &Entity<TerminalView>, e: &TerminalEvent, window: &mut Window, cx: &mut Context<Self>) {
        let is_active = self.active_terminal(cx).is_some_and(|t| &t == term);
        match e {
            TerminalEvent::TitleChanged => {
                if is_active {
                    self.refresh_title(window, cx);
                }
                cx.notify();
            }
            TerminalEvent::CwdChanged(cwd) => {
                // the layout keeps each terminal's folder
                self.save_soon(cx);
                if is_active {
                    let cwd = cwd.clone();
                    self.tree.update(cx, |tree, cx| tree.follow_cwd(cwd, cx));
                }
                cx.notify();
            }
            TerminalEvent::Exited(_) => cx.notify(),
            TerminalEvent::Bell | TerminalEvent::Notify { .. } => {
                let window_active = window.is_window_active();
                if !(is_active && window_active) {
                    term.update(cx, |t, cx| t.set_attention(cx));
                }
                if !window_active {
                    self.flash(window);
                }
                cx.notify();
            }
            TerminalEvent::StatusChanged => {
                // a program that waits for the user or finished while the window is elsewhere
                use inal_term::Activity;
                let wants_look = matches!(term.read(cx).activity(), Some(Activity::Waiting | Activity::Done { fade: 1.0 } | Activity::Error { fade: 1.0 }));
                if wants_look && !window.is_window_active() {
                    self.flash(window);
                }
                if is_active {
                    self.refresh_title(window, cx);
                }
                cx.notify();
            }
            TerminalEvent::OpenPath(p) => self.open_file(p, cx),
        }
    }

    /// A file from the tree or a ctrl-click: in `$EDITOR` (typed into the active terminal) when that is set, else
    /// with the program Windows has for it. A folder becomes the tree's root.
    fn open_file(&mut self, path: &Path, cx: &mut Context<Self>) {
        if path.is_dir() {
            // with the file tree in view it shows the folder; with it closed a click on a folder did nothing that
            // could be seen, so the folder opens in the file manager
            if self.state.sidebar_open {
                let p = path.to_path_buf();
                self.tree.update(cx, |tree, cx| tree.set_root(p, cx));
            } else {
                cx.open_with_system(path);
            }
            return;
        }
        let editor = std::env::var("VISUAL").ok().or_else(|| std::env::var("EDITOR").ok()).filter(|e| !e.trim().is_empty());
        if let (Some(editor), Some(t)) = (editor, self.active_terminal(cx)) {
            let quoted = typed_paths(&t, &[path.to_path_buf()], cx);
            let line = format!("{} {}\r", editor.trim(), quoted.trim_end());
            t.update(cx, |t, cx| t.send_text(&line, cx));
        } else {
            cx.open_with_system(path);
        }
    }

    fn sync_icon_theme(&mut self, cx: &mut Context<Self>) {
        let now = inal_zed::active_icon_theme(cx);
        let same = match (&now, &self.icon_theme) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        self.icon_theme = now.clone();
        self.tree.update(cx, |tree, cx| match now {
            Some(theme) => tree.set_icon_provider(Arc::new(ZedIcons(theme)), cx),
            None => tree.clear_icon_provider(cx),
        });
    }

    // ---- sidebar, zoom, state --------------------------------------------------------------------------------------

    fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.sidebar_open = !self.state.sidebar_open;
        if !self.state.sidebar_open && self.tree.read(cx).focus_handle(cx).contains_focused(window, cx) {
            self.focus_terminal(window, cx);
        }
        self.state.save();
        cx.notify();
    }

    fn focus_tree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.state.sidebar_open {
            self.state.sidebar_open = true;
            self.state.save();
        }
        let handle = self.tree.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        cx.notify();
    }

    fn focus_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(t) = self.active_terminal(cx) {
            let handle = t.read(cx).focus_handle(cx);
            handle.focus(window, cx);
        }
    }

    fn zoom(&mut self, delta: Option<f32>, cx: &mut Context<Self>) {
        let Some(t) = self.active_terminal(cx) else { return };
        t.update(cx, |t, cx| {
            let size = delta.map(|d| t.font_size(cx) + d);
            t.set_font_size(size, cx);
        });
    }

    /// Saves the layout a moment after the last change (a divider being dragged changes it many times).
    fn save_soon(&mut self, cx: &mut Context<Self>) {
        self.save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(900)).await;
            let _ = this.update(cx, |this, cx| {
                this.state.layout = Some(this.panes.read(cx).serialize(cx));
                this.state.save();
            });
        }));
    }

    /// Lets every terminal of this window go to the session host (kept for the next start) and says where the window
    /// is and what it shows, for a restart.
    pub fn hand_off(&mut self, window: &mut Window, cx: &mut Context<Self>) -> crate::handoff::HandoffWindow {
        for t in self.live_terms().map(|(_, t)| t).collect::<Vec<_>>() {
            t.read(cx).detach(crate::handoff::KEEP_SECS);
        }
        self.save_state(window, cx);
        crate::handoff::HandoffWindow { window: self.state.window, layout: self.panes.read(cx).serialize(cx) }
    }

    fn save_state(&mut self, window: &Window, cx: &App) {
        let (rect, maximized) = match window.window_bounds() {
            WindowBounds::Windowed(b) => (b, false),
            WindowBounds::Maximized(b) | WindowBounds::Fullscreen(b) => (b, true),
        };
        self.state.window = Some(state::SavedWindow {
            rect: state::Rect {
                x: f32::from(rect.origin.x),
                y: f32::from(rect.origin.y),
                w: f32::from(rect.size.width),
                h: f32::from(rect.size.height),
            },
            maximized,
        });
        let layout = self.panes.read(cx).serialize(cx);
        self.state.layout = Some(layout);
        self.save_task = None;
        self.state.save();
    }

    // ---- palette and menu ------------------------------------------------------------------------------------------

    fn toggle_palette(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.palette.clone() {
            let same = p.read(cx).mode() == mode;
            p.update(cx, |p, cx| p.close(cx));
            if same {
                return;
            }
        }
        self.close_menu(cx);
        let returning = window.focused(cx).filter(|f| !self.palette.as_ref().is_some_and(|p| p.read(cx).owns(f, cx)));
        if returning.is_some() {
            self.palette_return = returning;
        }
        let source: crate::palette::Source = Box::new(palette_rows);
        let palette = cx.new(|cx| Palette::new(mode, source, window, cx));
        cx.subscribe_in(&palette, window, |this, palette, e: &PaletteEvent, window, cx| match e {
            PaletteEvent::Run(cmd) => {
                this.return_focus(window, cx);
                this.run(cmd.clone(), window, cx);
            }
            PaletteEvent::Closing => this.return_focus(window, cx),
            PaletteEvent::Gone => {
                if this.palette.as_ref() == Some(palette) {
                    this.palette = None;
                    cx.notify();
                }
            }
        })
        .detach();
        self.palette = Some(palette);
        cx.notify();
    }

    fn return_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.palette_return.clone() {
            Some(f) => f.focus(window, cx),
            None => self.focus_terminal(window, cx),
        }
    }

    fn run(&mut self, cmd: Cmd, window: &mut Window, cx: &mut Context<Self>) {
        match cmd {
            Cmd::Action(a) => window.dispatch_action(a, cx),
            Cmd::Shell(id) => self.open_shell(&id, window, cx),
            Cmd::Theme(name) => inal_zed::apply_theme(&name, cx),
            Cmd::IconTheme(name) => inal_zed::apply_icon_theme(&name, cx),
            Cmd::Open(mode) => self.toggle_palette(mode, window, cx),
            Cmd::RenameTab(name) => {
                if let Some(t) = self.active_terminal(cx) {
                    t.update(cx, |t, cx| t.set_name(Some(name), cx));
                    self.save_soon(cx);
                }
            }
        }
    }

    /// Asks for a name for the active terminal's tab (the palette, with the current name filled in).
    fn rename_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(t) = self.active_terminal(cx) else { return };
        let current = t.read(cx).name().map(|n| n.to_string()).unwrap_or_default();
        if self.palette.as_ref().is_some_and(|p| p.read(cx).mode() == Mode::Rename) {
            return;
        }
        self.toggle_palette(Mode::Rename, window, cx);
        if let Some(p) = &self.palette {
            p.update(cx, |p, cx| p.set_query(&current, window, cx));
        }
    }

}

fn palette_rows(mode: Mode, cx: &App) -> Vec<Row> {
        match mode {
            Mode::Commands => command_rows(cx),
            Mode::Shells => shell_rows(cx),
            // the palette makes its own row from what is typed
            Mode::Rename => Vec::new(),
            Mode::Themes => {
                let applied = inal_zed::applied_theme(cx);
                let mut rows = vec![{
                    let mut r = Row::new(t!("rustyfiles' look"), IconName::SunMoon, Cmd::Theme(String::new())).keywords("rustyfiles default none");
                    r.preview = Some(String::new());
                    r.note = applied.is_empty().then(|| t!("current").into());
                    r
                }];
                for e in inal_zed::installed_themes(cx) {
                    let mut r = Row::new(e.name.clone(), IconName::Palette, Cmd::Theme(e.name.to_string()))
                        .keywords(&format!("{} {}", e.family, if e.dark { "dark" } else { "light" }));
                    r.swatch = Some((e.swatch.background, e.swatch.accent));
                    r.preview = Some(e.name.to_string());
                    r.note = e.applied.then(|| t!("current").into());
                    rows.push(r);
                }
                rows.push(Row::new(t!("Browse more themes…"), IconName::Puzzle, Cmd::Action(Box::new(keys::OpenExtensions))).keywords("extensions install"));
                rows
            }
            Mode::IconThemes => {
                let current = Settings::get(cx).zed_icon_theme.clone();
                let mut rows = vec![{
                    let mut r = Row::new(t!("Built-in icons"), IconName::FolderTree, Cmd::IconTheme(String::new()));
                    r.note = current.is_empty().then(|| t!("current").into());
                    r
                }];
                for e in inal_zed::installed_icon_themes(cx) {
                    let mut r = Row::new(e.name.clone(), IconName::FolderTree, Cmd::IconTheme(e.name.to_string())).keywords(&e.family);
                    r.note = e.applied.then(|| t!("current").into());
                    rows.push(r);
                }
                rows.push(Row::new(t!("Browse more icon themes…"), IconName::Puzzle, Cmd::Action(Box::new(keys::OpenExtensions))).keywords("extensions install"));
                rows
            }
        }
    }

impl Workspace {
    fn open_menu(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        if self.menu.as_ref().is_some_and(|m| !m.closing) {
            self.close_menu(cx);
            return;
        }
        self.clock.tick(Instant::now());
        let now = self.clock.now();
        let mut appear = Motion::at(MENU_OPEN, 0.);
        appear.set_target(1., now, Theme::get(cx).animate());
        self.menu = Some(ShellMenu { at, opened: now, appear, closing: false });
        cx.notify();
    }

    fn close_menu(&mut self, cx: &mut Context<Self>) {
        let animate = Theme::get(cx).animate();
        let now = self.clock.now();
        if let Some(m) = &mut self.menu
            && !m.closing
        {
            m.closing = true;
            let v = m.appear.value(now).clamp(0., 1.);
            m.appear = Motion::at(springs::SNAPPY, v);
            m.appear.set_target(0., now, animate);
            cx.notify();
        }
    }

    fn pick_from_menu(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.close_menu(cx);
        self.open_shell(&id, window, cx);
    }

    // ---- backdrop --------------------------------------------------------------------------------------------------

    /// Puts the theme's backdrop on the window: HyperGlass (Mica until it runs, and for good if it fails), a system
    /// material or opaque.
    fn sync_backdrop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let theme = Theme::get(cx);
        let (look, dark) = (theme.look, theme.look.palette.dark);
        let want_glass = look.glass && Glass::AVAILABLE;
        let (hg, freeze) = (theme.sources.rf.hg, theme.sources.rf.hg_freeze_behind);
        if want_glass && self.glass_look != Some((hg, freeze)) {
            // the glass looks as it does in rustyfiles (its Settings › HyperGlass)
            self.glass_look = Some((hg, freeze));
            Glass::set_look(hg, freeze);
        }
        let key = (want_glass, look.material);
        if self.applied != Some(key) {
            if self.applied.is_some_and(|(g, _)| g != want_glass) {
                // the user chose again: an earlier failure is old news
                self.glass.clear_failure();
            }
            self.applied = Some(key);
            if self.glass.is_on() {
                self.glass.stop();
                Theme::set_glass_shown(false, cx);
                // "Transparent" turns on an accent policy the Mica calls don't turn off: clear it first
                window.set_background_appearance(WindowBackgroundAppearance::Opaque);
            }
            window.set_background_appearance(look.material);
            if want_glass && self.glass.failure().is_none() {
                self.start_glass(dark, window, cx);
            }
        }
        self.glass.set_dark(dark);
    }

    fn start_glass(&mut self, dark: bool, window: &mut Window, cx: &mut Context<Self>) {
        let hwnd = hwnd_of(window);
        if !self.glass.start(hwnd, dark) {
            log::warn!("HyperGlass did not start: {}", self.glass.failure().unwrap_or_default());
            return;
        }
        // The engine reports from its own thread: ask every 50 ms until it has drawn, then every 500 ms so a glass
        // lost later (a removed graphics device) is noticed quickly.
        let generation = self.glass.generation();
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let Ok(shown) = this.update(cx, |ws, _| ws.glass.shown()) else { break };
                let ms = if shown { 500 } else { 50 };
                cx.background_executor().timer(Duration::from_millis(ms)).await;
                let Ok(go_on) = this.update_in(cx, |ws, window, cx| match ws.glass.poll(generation) {
                    Poll::Stop => false,
                    Poll::Starting => true,
                    Poll::Running { first } => {
                        if first {
                            window.set_background_appearance(WindowBackgroundAppearance::Transparent);
                            Theme::set_glass_shown(true, cx);
                        }
                        true
                    }
                    Poll::Failed => {
                        Theme::set_glass_shown(false, cx);
                        window.set_background_appearance(WindowBackgroundAppearance::Opaque);
                        window.set_background_appearance(Theme::get(cx).look.material);
                        cx.notify();
                        false
                    }
                }) else {
                    break;
                };
                if !go_on {
                    break;
                }
            }
        })
        .detach();
    }

    // ---- drawing ---------------------------------------------------------------------------------------------------

    fn render_title_bar(&mut self, now: f64, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::get(cx);
        let (p, animate) = (*theme.palette(), theme.animate());
        let term = self.active_terminal(cx);
        let cwd = term.as_ref().and_then(|t| t.read(cx).cwd());
        let shell = term.as_ref().and_then(|t| t.read(cx).shell().cloned());
        let sidebar_open = self.state.sidebar_open;
        // the logo's mark turns a whole turn on a bouncy spring as the tree opens, and back as it closes
        self.logo_turn.set_target(if sidebar_open { 1. } else { 0. }, now, animate);
        let logo_turn = self.logo_turn.value(now);
        if self.logo_turn.running(now) {
            window.request_animation_frame();
        }

        // the chevron turns half a turn while the menu is open
        let open = self.menu.as_ref().is_some_and(|m| !m.closing);
        self.chevron_turn.set_target(if open { 1. } else { 0. }, now, animate);
        let turn = self.chevron_turn.value(now);
        if self.chevron_turn.running(now) {
            window.request_animation_frame();
        }

        let default_name: SharedString = {
            let id = shells::default_id(cx);
            shells::list(cx).iter().find(|s| s.id == id).map(|s| s.name.clone()).unwrap_or_else(|| t!("Terminal").to_string()).into()
        };
        // gpui-kit's title bar never shrinks what it is given, so a narrow window would push the caption buttons out of
        // sight: the bar gets exactly the room left of them, and drops what matters least as the window narrows.
        let bar_w = (f32::from(window.viewport_size().width) - TITLE_LEFT_PAD - CAPTION_BUTTONS_W).max(0.);
        let bounds_slot = self.chevron_bounds.clone();
        let split_button = div()
            .flex()
            .items_center()
            .h(px(26.))
            .rounded(px(7.))
            .border_1()
            .border_color(p.divider)
            .bg(p.tile_bg)
            .child(
                div()
                    .id("new-tab")
                    // (a hitbox of its own: otherwise the title bar's drag area takes the click)
                    .occlude()
                    .h_full()
                    .px(px(8.))
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .rounded_l(px(7.))
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .active(|s| s.bg(p.pressed))
                    .child(icon(names::NEW_TERMINAL, px(14.), p.text))
                    .when(bar_w >= 760., |d| d.child(div().text_xs().text_color(p.text_secondary).child(default_name.clone())))
                    .tooltip(move |window, cx| {
                        inal_ui::widgets::tooltip(format!("{} · {}", t!("New tab"), default_name).into(), Some(hints::NEW_TAB.into()), window, cx)
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.open_terminal(None, None, window, cx))),
            )
            .child(div().w(px(1.)).h(px(14.)).bg(p.divider))
            .child(
                div()
                    .id("new-tab-menu")
                    // (a hitbox of its own: otherwise the title bar's drag area takes the click)
                    .occlude()
                    .h_full()
                    .w(px(22.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_r(px(7.))
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .active(|s| s.bg(p.pressed))
                    .child(canvas(move |b, _, _| bounds_slot.set(Some(b)), |_, _, _, _| {}).absolute().size_full())
                    .child(
                        svg()
                            .path(IconName::ChevronDown.path())
                            .size(px(12.))
                            .text_color(if open { p.accent } else { p.text_secondary })
                            .with_transformation(Transformation::rotate(radians(std::f32::consts::PI * turn))),
                    )
                    .tooltip(|window, cx| inal_ui::widgets::tooltip(t!("Open a shell").into(), None, window, cx))
                    .on_click(cx.listener(|this, _, _, cx| {
                        let at = this.chevron_bounds.get().map(|b| b.bottom_right() - point(px(MENU_W), px(-6.))).unwrap_or(point(px(200.), px(40.)));
                        this.open_menu(at, cx);
                    })),
            );

        TitleBar::new().bg(p.titlebar_bg).border_color(Hsla { a: 0.0, ..p.divider }).child(
            div()
                .flex()
                .flex_none()
                .w(px(bar_w))
                .min_w_0()
                .overflow_hidden()
                .h_full()
                .items_center()
                .justify_between()
                .gap(px(if bar_w < 520. { 6. } else { 12. }))
                .pr(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            // the logo's mark is the file tree's button (Ctrl+Shift+B); the wordmark stays part of the drag area
                            div()
                                .id("logo")
                                .occlude()
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .size(px(28.))
                                .rounded(px(7.))
                                .cursor_pointer()
                                .when(sidebar_open, |d| d.bg(Hsla { a: 0.14, ..p.accent }))
                                .hover(move |s| s.bg(p.hover))
                                .active(move |s| s.bg(p.pressed))
                                .tooltip(|window, cx| {
                                    inal_ui::widgets::tooltip(
                                        t!("Show or hide the file tree").into(),
                                        Some(hints::TOGGLE_SIDEBAR.into()),
                                        window,
                                        cx,
                                    )
                                })
                                .on_click(cx.listener(|this, _, window, cx| this.toggle_sidebar(window, cx)))
                                .child(
                                    svg()
                                        .path(LOGO_ICON)
                                        .w(px(15.))
                                        .h(px(16.5))
                                        .flex_none()
                                        .text_color(if sidebar_open { p.accent } else { p.text })
                                        .with_transformation(Transformation::rotate(radians(
                                            logo_turn * std::f32::consts::TAU,
                                        ))),
                                ),
                        )
                        // Custom "PHANTOM" wordmark rendered in the UI font next to the animated mark
                        .when(bar_w >= 560., |d| {
                            d.child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(p.text)
                                    .child("Phantom"),
                            )
                        }),
                )
                .child(self.breadcrumb(cwd.as_deref(), shell.as_ref(), cx))
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(2.))
                        .child(split_button)
                        .child(div().w(px(6.)))
                        .when(bar_w >= 620., |d| d.child(
                            icon_button("new-wsl", IconName::Server)
                                .tooltip("New WSL Ubuntu tab")
                                .keys(hints::NEW_WSL)
                                .on_click(cx.listener(|this, _, window, cx| this.open_wsl_tab(window, cx))),
                        ))
                        .when(bar_w >= 440., |d| d.child(
                            icon_button("split-right", names::SPLIT_RIGHT)
                                .tooltip(t!("Split right"))
                                .keys(hints::SPLIT_RIGHT)
                                .on_click(cx.listener(|this, _, window, cx| this.split(SplitDirection::Right, window, cx))),
                        ))
                        .when(bar_w >= 440., |d| d.child(
                            icon_button("split-down", names::SPLIT_DOWN)
                                .tooltip(t!("Split down"))
                                .keys(hints::SPLIT_DOWN)
                                .on_click(cx.listener(|this, _, window, cx| this.split(SplitDirection::Down, window, cx))),
                        ))
                        .when(bar_w >= 360., |d| d.child(
                            icon_button("palette", names::PALETTE)
                                .tooltip(t!("Command palette"))
                                .keys(hints::PALETTE)
                                .on_click(cx.listener(|this, _, window, cx| this.toggle_palette(Mode::Commands, window, cx))),
                        ))
                        .child(
                            icon_button("settings", names::SETTINGS)
                                .tooltip(t!("Settings"))
                                .keys(hints::SETTINGS)
                                .on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx))),
                        ),
                ),
        )
        .into_any_element()
    }

    /// The active terminal's folder as clickable segments (the last ones, so it stays short); a click shows that folder
    /// in the file tree.
    fn breadcrumb(&self, cwd: Option<&Path>, shell: Option<&ShellProfile>, cx: &mut Context<Self>) -> AnyElement {
        let p = *Theme::get(cx).palette();
        let mut row = div().flex().flex_1().min_w_0().items_center().justify_center().gap(px(2.)).text_xs().overflow_hidden();
        let Some(cwd) = cwd else { return row.into_any_element() };
        if let Some(s) = shell {
            row = row.child(div().mr(px(4.)).child(icon(shells::icon_of(s), px(12.), p.accent)));
        }
        let mut parts: Vec<PathBuf> = cwd.ancestors().map(Path::to_path_buf).collect();
        parts.reverse();
        let total = parts.len();
        let shown = parts.iter().enumerate().skip(total.saturating_sub(4));
        if total > 4 {
            row = row.child(div().text_color(p.text_tertiary).child("…")).child(icon(IconName::ChevronRight, px(10.), p.text_tertiary));
        }
        for (i, part) in shown {
            let last = i + 1 == total;
            let name = part.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| part.display().to_string());
            let target = part.clone();
            row = row.child(
                div()
                    .id(("crumb", i))
                    // (a hitbox of its own: otherwise the title bar's drag area takes the click)
                    .occlude()
                    .px(px(5.))
                    .py(px(2.))
                    .rounded(px(5.))
                    .truncate()
                    .cursor_pointer()
                    .text_color(if last { p.text } else { p.text_secondary })
                    .when(last, |d| d.font_weight(FontWeight::MEDIUM))
                    .hover(|s| s.bg(p.hover).text_color(p.text))
                    .child(name)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let t = target.clone();
                        if !this.state.sidebar_open {
                            this.state.sidebar_open = true;
                            this.state.save();
                        }
                        this.tree.update(cx, |tree, cx| tree.set_root(t, cx));
                        cx.notify();
                    })),
            );
            if !last {
                row = row.child(icon(IconName::ChevronRight, px(10.), p.text_tertiary));
            }
        }
        row.into_any_element()
    }

    fn render_status_bar(&self, cx: &App) -> AnyElement {
        let theme = Theme::get(cx);
        let p = *theme.palette();
        let term = self.active_terminal(cx);
        let t = term.as_ref().map(|t| t.read(cx));
        let shell = t.and_then(|t| t.shell());
        let shell_icon = shell.map(shells::icon_of).unwrap_or(names::TERMINAL);
        let shell_name: SharedString = shell.map(|s| s.name.clone()).unwrap_or_else(|| t!("Terminal").to_string()).into();
        let cwd: SharedString = t.and_then(|t| t.cwd()).map(|p| p.display().to_string()).unwrap_or_default().into();
        let grid: Option<SharedString> = t.and_then(|t| t.grid_size()).map(|(c, r)| format!("{c}×{r}").into());
        let exited = t.is_some_and(|t| t.exited().is_some());
        let theme_name: SharedString = {
            let n = inal_zed::applied_theme(cx);
            if n.is_empty() { "rustyfiles".into() } else { n }
        };
        let backdrop: SharedString = if self.glass.shown() {
            t!("HyperGlass").into()
        } else if let Some(why) = self.glass.failure() {
            format!("{} · {why}", t!("Mica")).into()
        } else {
            match theme.look.material {
                WindowBackgroundAppearance::MicaBackdrop | WindowBackgroundAppearance::MicaAltBackdrop => t!("Mica").into(),
                WindowBackgroundAppearance::Blurred => t!("Acrylic").into(),
                _ => t!("Solid").into(),
            }
        };
        let dot = || div().size(px(3.)).rounded_full().bg(p.text_tertiary).opacity(0.6);
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .h(px(STATUS_HEIGHT))
            .px(px(12.))
            .gap(px(12.))
            .text_size(px(11.))
            .text_color(p.text_tertiary)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(5.))
                            .text_color(p.text_secondary)
                            .child(icon(shell_icon, px(11.), if exited { p.danger } else { p.accent }))
                            .child(shell_name),
                    )
                    .child(dot())
                    .child(div().truncate().child(cwd)),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .when_some(crate::update::pending_version(), |d, v| {
                        d.child(
                            div()
                                .id("update-ready")
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .h(px(18.))
                                .px(px(7.))
                                .rounded(px(5.))
                                .bg(Hsla { a: 0.16, ..p.accent })
                                .text_color(p.text)
                                .cursor_pointer()
                                .hover(|s| s.bg(Hsla { a: 0.26, ..p.accent }))
                                .child(icon(IconName::CircleArrowUp, px(11.), p.accent))
                                .child(inal_ui::i18n::fill(t!("Restart to update to {version}"), &[("version", &v)]))
                                .tooltip(|window, cx| inal_ui::widgets::tooltip(t!("Running programs keep running").into(), None, window, cx))
                                .on_click(|_, window, cx| window.dispatch_action(Box::new(keys::RestartToUpdate), cx)),
                        )
                        .child(dot())
                    })
                    .when_some(grid, |d, g| d.child(g).child(dot()))
                    .child(div().flex().items_center().gap(px(4.)).child(icon(IconName::Palette, px(11.), p.text_tertiary)).child(theme_name))
                    .child(dot())
                    .child(backdrop)
                    .child(dot())
                    .child(concat!("v", env!("CARGO_PKG_VERSION"))),
            )
            .into_any_element()
    }

    fn render_menu(&mut self, now: f64, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        let v = menu.appear.value(now);
        if menu.closing && (v <= 0.02 || !menu.appear.running(now)) {
            self.menu = None;
            return None;
        }
        if menu.appear.running(now) {
            window.request_animation_frame();
        }
        let (at, opened, closing) = (menu.at, menu.opened, menu.closing);
        let theme = Theme::get(cx);
        let (p, animate) = (*theme.palette(), theme.animate());
        let fade = v.clamp(0., 1.);
        let default_id = shells::default_id(cx);
        let list: Vec<ShellProfile> = shells::list(cx).to_vec();
        let ready = cx.try_global::<shells::Shells>().is_some_and(|s| s.ready);

        let mut items = div().flex().flex_col().p(px(5.));
        let mut settled = true;
        for (i, s) in list.iter().enumerate() {
            // rows follow the panel in, one after another
            let (r, vel) = if animate && !closing { MENU_OPEN.eval(0., 0., 1., (now - opened - i as f64 * 0.022).max(0.)) } else { (1., 0.) };
            if animate && !closing && ((1. - r).abs() > 0.002 || vel.abs() > 0.01) {
                settled = false;
            }
            let r = r as f32;
            let id = s.id.clone();
            items = items.child(
                div()
                    .id(("shell", i))
                    .relative()
                    .left(px((1. - r) * -8.))
                    .opacity(r.clamp(0., 1.))
                    .h(px(32.))
                    .px(px(9.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .rounded(px(7.))
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .active(|s| s.bg(p.pressed))
                    .child(
                        div()
                            .size(px(22.))
                            .flex_none()
                            .rounded(px(6.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(Hsla { a: 0.14, ..p.accent })
                            .child(icon(shells::icon_of(s), px(13.), p.accent)),
                    )
                    .child(div().flex_1().min_w_0().truncate().text_sm().child(s.name.clone()))
                    .when(s.id == default_id, |d| {
                        d.child(div().flex_none().text_xs().text_color(p.text_tertiary).child(t!("default")))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| this.pick_from_menu(id.clone(), window, cx))),
            );
        }
        if !ready {
            items = items.child(div().h(px(30.)).px(px(10.)).flex().items_center().text_xs().text_color(p.text_tertiary).child(t!("Looking for shells…")));
        }
        if !settled {
            window.request_animation_frame();
        }
        let footer = div()
            .id("menu-settings")
            .mx(px(5.))
            .mb(px(5.))
            .h(px(30.))
            .px(px(9.))
            .flex()
            .items_center()
            .gap(px(10.))
            .rounded(px(7.))
            .text_xs()
            .text_color(p.text_secondary)
            .cursor_pointer()
            .hover(|s| s.bg(p.hover).text_color(p.text))
            .child(icon(IconName::Settings, px(13.), p.text_tertiary))
            .child(t!("Default shell…"))
            .on_click(cx.listener(|this, _, window, cx| {
                this.close_menu(cx);
                this.open_settings(window, cx);
            }));

        let viewport = window.viewport_size();
        let x = f32::from(at.x).clamp(8., (f32::from(viewport.width) - MENU_W - 8.).max(8.));
        let y = f32::from(at.y) - (1. - v) * 8.;
        let shadow = BoxShadow { color: Hsla { a: 0.3 * fade, ..gpui_kit::black() }, offset: point(px(0.), px(12.)), blur_radius: px(32.), spread_radius: px(-6.), inset: false };
        let panel = div()
            .absolute()
            .left(px(x + (1. - v) * MENU_W * 0.03))
            .top(px(y))
            .w(px(MENU_W * (0.94 + 0.06 * v.min(1.05))))
            .opacity(fade)
            .flex()
            .flex_col()
            .rounded(px(11.))
            .bg(p.card_bg)
            .border_1()
            .border_color(p.border)
            .shadow(vec![shadow])
            .text_color(p.text)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(div().px(px(14.)).pt(px(9.)).pb(px(2.)).text_xs().font_weight(FontWeight::SEMIBOLD).text_color(p.text_tertiary).child(t!("NEW TAB")))
            .child(items)
            .child(div().h(px(1.)).mx(px(10.)).bg(p.divider))
            .child(div().pt(px(5.)).child(footer));
        Some(
            div()
                .id("menu-scrim")
                .absolute()
                .inset_0()
                .occlude()
                .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.close_menu(cx)))
                .on_mouse_down(MouseButton::Right, cx.listener(|this, _, _, cx| this.close_menu(cx)))
                .child(panel)
                .into_any_element(),
        )
    }
}

/// An item made while the pane group was being built, for the workspace to subscribe to.
enum Made {
    Term(Entity<TermHost>, Entity<TerminalView>),
    Settings(Entity<SettingsPage>),
    Extensions(Entity<ExtensionsPage>),
}

fn make_terminal(opts: SpawnOptions, window: &mut Window, cx: &mut App) -> (Box<dyn PaneItem>, Made) {
    let term = cx.new(|cx| TerminalView::new(opts, window, cx));
    let host = cx.new(|_| TermHost { term: term.clone() });
    (Box::new(TerminalItem { host: host.clone() }), Made::Term(host, term))
}

fn make_settings(window: &mut Window, cx: &mut App) -> (Box<dyn PaneItem>, Made) {
    let view = cx.new(|cx| SettingsPage::new(window, cx));
    let item = PageItem { view: view.clone(), title: t!("Settings").into(), icon: names::SETTINGS.path(), key: "settings" };
    (Box::new(item), Made::Settings(view))
}

fn make_extensions(window: &mut Window, cx: &mut App) -> (Box<dyn PaneItem>, Made) {
    let view = cx.new(|cx| ExtensionsPage::new(window, cx));
    let item = PageItem { view: view.clone(), title: t!("Extensions").into(), icon: names::EXTENSIONS.path(), key: "extensions" };
    (Box::new(item), Made::Extensions(view))
}

/// An item from a saved layout. A terminal whose folder is gone starts in the home folder.
fn make_saved(key: &str, made: &Rc<std::cell::RefCell<Vec<Made>>>, window: &mut Window, cx: &mut App) -> Option<Box<dyn PaneItem>> {
    let (item, m) = match parse_key(key)? {
        Saved::Terminal { shell, cwd, session, name } => {
            let shell = (!shell.is_empty()).then(|| inal_term::pick_shell(&shell)).flatten();
            make_terminal(SpawnOptions { shell, cwd: cwd.filter(|c| c.is_dir()), attach: session, name, ..Default::default() }, window, cx)
        }
        Saved::Settings => make_settings(window, cx),
        Saved::Extensions => make_extensions(window, cx),
    };
    made.borrow_mut().push(m);
    Some(item)
}

fn home() -> PathBuf {
    std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

fn command_rows(cx: &App) -> Vec<Row> {
    use inal_term::actions as term;
    let a = |a: Box<dyn Action>| Cmd::Action(a);
    let mut rows = vec![
        Row::new(t!("New tab"), names::NEW_TERMINAL, a(Box::new(keys::NewTab))).keys(hints::NEW_TAB).keywords("new terminal tab"),
        Row::new("New WSL Ubuntu tab", IconName::Server, a(Box::new(keys::NewWslTab))).keys(hints::NEW_WSL).keywords("wsl ubuntu linux bash"),
        Row::new("Cycle Ghostty visual shader (None / Glow / CRT / Cyber)", IconName::Palette, a(Box::new(keys::CycleVisualEffect))).keys(hints::CYCLE_FX).keywords("shader crt scanlines neon glow ghostty"),
        Row::new(t!("New tab with…"), IconName::SquareTerminal, Cmd::Open(Mode::Shells)).keywords("shell profile powershell cmd bash wsl"),
    ];
    for s in shells::list(cx) {
        rows.push(
            Row::new(inal_ui::i18n::fill(t!("New tab: {shell}"), &[("shell", &s.name)]), shells::icon_of(s), Cmd::Shell(s.id.clone()))
                .keywords(&format!("new tab shell {} {}", s.name, s.id)),
        );
    }
    rows.extend([
        Row::new(t!("New window"), IconName::AppWindow, a(Box::new(keys::NewWindow))).keys(hints::NEW_WINDOW),
        Row::new(t!("New window as administrator"), IconName::AppWindow, a(Box::new(keys::NewAdminWindow))).keywords("admin administrator elevated runas sudo yönetici"),
        Row::new(t!("Split right"), names::SPLIT_RIGHT, a(Box::new(keys::SplitRight))).keys(hints::SPLIT_RIGHT).keywords("split pane vertical"),
        Row::new(t!("Split down"), names::SPLIT_DOWN, a(Box::new(keys::SplitDown))).keys(hints::SPLIT_DOWN).keywords("split pane horizontal"),
        Row::new(t!("Split left"), names::SPLIT_RIGHT, a(Box::new(keys::SplitLeft))).keywords("split pane"),
        Row::new(t!("Split up"), names::SPLIT_DOWN, a(Box::new(keys::SplitUp))).keywords("split pane"),
        Row::new(t!("Close tab"), names::CLOSE, a(Box::new(keys::ClosePane))).keys(hints::CLOSE).keywords("close tab"),
        Row::new(t!("Rename tab…"), IconName::PencilLine, a(Box::new(keys::RenameTab))).keywords("rename tab name title label"),
        Row::new(t!("Close pane"), names::CLOSE, a(Box::new(keys::CloseSplit))).keywords("close pane split"),
        Row::new(t!("Focus pane on the left"), IconName::ArrowLeft, a(Box::new(keys::FocusLeft))).keys(hints::FOCUS_LEFT),
        Row::new(t!("Focus pane on the right"), IconName::ArrowRight, a(Box::new(keys::FocusRight))).keys(hints::FOCUS_RIGHT),
        Row::new(t!("Focus pane above"), IconName::ArrowUp, a(Box::new(keys::FocusUp))).keys(hints::FOCUS_UP),
        Row::new(t!("Focus pane below"), IconName::ArrowDown, a(Box::new(keys::FocusDown))).keys(hints::FOCUS_DOWN),
        Row::new(t!("Next tab"), IconName::ChevronRight, a(Box::new(keys::NextTab))).keys(hints::NEXT_TAB),
        Row::new(t!("Previous tab"), IconName::ChevronLeft, a(Box::new(keys::PrevTab))).keys(hints::PREV_TAB),
        Row::new(t!("Move tab left"), IconName::ChevronsLeft, a(Box::new(keys::MoveTabLeft))),
        Row::new(t!("Move tab right"), IconName::ChevronsRight, a(Box::new(keys::MoveTabRight))),
        Row::new(t!("Maximize pane"), IconName::Maximize2, a(Box::new(keys::ToggleZoom))).keys(hints::ZOOM).keywords("zoom maximize restore"),
        Row::new(t!("Even out panes"), IconName::Columns2, a(Box::new(keys::Equalize))).keywords("equalize balance sizes"),
        Row::new(t!("Toggle file tree"), names::SIDEBAR, a(Box::new(keys::ToggleSidebar))).keys(hints::TOGGLE_SIDEBAR).keywords("sidebar explorer"),
        Row::new(t!("Focus file tree"), IconName::FolderTree, a(Box::new(keys::FocusFileTree))).keys(hints::FILE_TREE).keywords("explorer sidebar"),
        Row::new(t!("Select theme…"), names::THEME, Cmd::Open(Mode::Themes)).keywords("color theme colour scheme zed"),
        Row::new(t!("Select icon theme…"), IconName::FolderTree, Cmd::Open(Mode::IconThemes)).keywords("file icons zed"),
        Row::new(t!("Extensions"), names::EXTENSIONS, a(Box::new(keys::OpenExtensions))).keys(hints::EXTENSIONS).keywords("zed themes install"),
        Row::new(t!("Settings"), names::SETTINGS, a(Box::new(keys::OpenSettings))).keys(hints::SETTINGS).keywords("preferences options"),
        Row::new(t!("Bigger font"), IconName::Plus, a(Box::new(keys::ZoomIn))).keys(hints::FONT_BIGGER).keywords("font size zoom in increase"),
        Row::new(t!("Smaller font"), IconName::Minus, a(Box::new(keys::ZoomOut))).keys(hints::FONT_SMALLER).keywords("font size zoom out decrease"),
        Row::new(t!("Reset font size"), IconName::RotateCcw, a(Box::new(keys::ZoomReset))).keys(hints::FONT_RESET).keywords("font size zoom"),
        Row::new(t!("Find in terminal"), names::SEARCH, a(Box::new(term::Find))).keys(hints::FIND).keywords("search"),
        Row::new(t!("Copy"), names::COPY, a(Box::new(term::Copy))).keys(hints::COPY),
        Row::new(t!("Paste"), names::PASTE, a(Box::new(term::Paste))).keys(hints::PASTE),
        Row::new(t!("Select all"), IconName::TextCursorInput, a(Box::new(term::SelectAll))),
        Row::new(t!("Clear terminal"), IconName::Eraser, a(Box::new(term::Clear))).keywords("cls clear scrollback"),
        Row::new(t!("Scroll to top"), IconName::ArrowUpToLine, a(Box::new(term::ScrollToTop))),
        Row::new(t!("Scroll to bottom"), IconName::ArrowDownToLine, a(Box::new(term::ScrollToBottom))),
        Row::new(t!("Restart shell"), IconName::RotateCcw, a(Box::new(term::Restart))).keywords("restart respawn"),
        Row::new(t!("Restart inalterm"), IconName::RefreshCw, a(Box::new(keys::Restart))).keywords("restart inalterm relaunch reload keep running programs sessions"),
        Row::new(t!("Quit"), IconName::Power, a(Box::new(keys::Quit))).keywords("exit close app"),
    ]);
    if let Some(v) = crate::update::pending_version() {
        rows.insert(
            0,
            Row::new(inal_ui::i18n::fill(t!("Restart to update to {version}"), &[("version", &v)]), IconName::CircleArrowUp, a(Box::new(keys::RestartToUpdate)))
                .keywords("update upgrade new version"),
        );
    }
    rows
}

fn shell_rows(cx: &App) -> Vec<Row> {
    let default_id = shells::default_id(cx);
    shells::list(cx)
        .iter()
        .map(|s| {
            let mut r = Row::new(s.name.clone(), shells::icon_of(s), Cmd::Shell(s.id.clone())).keywords(&s.id);
            r.note = (s.id == default_id).then(|| t!("default").into());
            r
        })
        .collect()
}

/// gpui-kit's title bar: its left padding on Windows, and the minimize, maximize and close buttons (34 px each).
const TITLE_LEFT_PAD: f32 = 12.;
const CAPTION_BUTTONS_W: f32 = 3. * 34.;

impl Focusable for Workspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.clock.tick(Instant::now());
        let now = self.clock.now();
        let theme = Theme::get(cx);
        let p = *theme.palette();
        let animate = theme.animate();
        let ui_font = theme.fonts.ui_family.clone();
        // (over HyperGlass the palette's washes are already the thin veil: inal_ui::theme::glass_washes)
        let window_bg = p.window_bg;

        // the sidebar opens and closes on a spring; frames are asked for only while it moves
        let target = if self.state.sidebar_open { self.state.sidebar_width } else { 0. };
        self.sidebar.set_target(target, now, animate && !self.resizing_sidebar);
        let sidebar_w = self.sidebar.value(now).max(0.);
        if self.sidebar.running(now) {
            window.request_animation_frame();
        }
        let sidebar_fade = (sidebar_w / self.state.sidebar_width.max(1.)).clamp(0., 1.);

        let title_bar = self.render_title_bar(now, window, cx);
        let status_bar = self.render_status_bar(cx);
        let menu = self.render_menu(now, window, cx);
        div()
            .id("workspace")
            .key_context(keys::CONTEXT)
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(window_bg)
            .font_family(ui_font)
            .text_color(p.text)
            .on_action(cx.listener(|this, _: &keys::NewTab, window, cx| this.open_terminal(None, None, window, cx)))
            .on_action(cx.listener(|this, _: &keys::NewWslTab, window, cx| this.open_wsl_tab(window, cx)))
            .on_action(cx.listener(|this, _: &keys::CycleVisualEffect, _, cx| this.cycle_visual_effect(cx)))
            .on_action(cx.listener(|this, _: &keys::ClosePane, window, cx| this.panes.update(cx, |p, cx| p.close_active(window, cx))))
            .on_action(cx.listener(|this, _: &keys::CloseSplit, window, cx| this.panes.update(cx, |p, cx| p.close_active_pane(window, cx))))
            .on_action(cx.listener(|this, _: &keys::SplitRight, window, cx| this.split(SplitDirection::Right, window, cx)))
            .on_action(cx.listener(|this, _: &keys::SplitDown, window, cx| this.split(SplitDirection::Down, window, cx)))
            .on_action(cx.listener(|this, _: &keys::SplitLeft, window, cx| this.split(SplitDirection::Left, window, cx)))
            .on_action(cx.listener(|this, _: &keys::SplitUp, window, cx| this.split(SplitDirection::Up, window, cx)))
            .on_action(cx.listener(|this, _: &keys::FocusLeft, window, cx| this.focus_or_pass(SplitDirection::Left, window, cx)))
            .on_action(cx.listener(|this, _: &keys::FocusRight, window, cx| this.focus_or_pass(SplitDirection::Right, window, cx)))
            .on_action(cx.listener(|this, _: &keys::FocusUp, window, cx| this.focus_or_pass(SplitDirection::Up, window, cx)))
            .on_action(cx.listener(|this, _: &keys::FocusDown, window, cx| this.focus_or_pass(SplitDirection::Down, window, cx)))
            .on_action(cx.listener(|this, _: &keys::NextTab, window, cx| this.panes.update(cx, |p, cx| p.activate_next_tab(window, cx))))
            .on_action(cx.listener(|this, _: &keys::PrevTab, window, cx| this.panes.update(cx, |p, cx| p.activate_prev_tab(window, cx))))
            .on_action(cx.listener(|this, _: &keys::Tab1, window, cx| this.panes.update(cx, |p, cx| p.activate_tab(0, window, cx))))
            .on_action(cx.listener(|this, _: &keys::Tab2, window, cx| this.panes.update(cx, |p, cx| p.activate_tab(1, window, cx))))
            .on_action(cx.listener(|this, _: &keys::Tab3, window, cx| this.panes.update(cx, |p, cx| p.activate_tab(2, window, cx))))
            .on_action(cx.listener(|this, _: &keys::Tab4, window, cx| this.panes.update(cx, |p, cx| p.activate_tab(3, window, cx))))
            .on_action(cx.listener(|this, _: &keys::Tab5, window, cx| this.panes.update(cx, |p, cx| p.activate_tab(4, window, cx))))
            .on_action(cx.listener(|this, _: &keys::Tab6, window, cx| this.panes.update(cx, |p, cx| p.activate_tab(5, window, cx))))
            .on_action(cx.listener(|this, _: &keys::Tab7, window, cx| this.panes.update(cx, |p, cx| p.activate_tab(6, window, cx))))
            .on_action(cx.listener(|this, _: &keys::Tab8, window, cx| this.panes.update(cx, |p, cx| p.activate_tab(7, window, cx))))
            .on_action(cx.listener(|this, _: &keys::Tab9, window, cx| this.panes.update(cx, |p, cx| p.activate_tab(8, window, cx))))
            .on_action(cx.listener(|this, _: &keys::MoveTabLeft, _, cx| this.panes.update(cx, |p, cx| p.move_active_tab(-1, cx))))
            .on_action(cx.listener(|this, _: &keys::MoveTabRight, _, cx| this.panes.update(cx, |p, cx| p.move_active_tab(1, cx))))
            .on_action(cx.listener(|this, _: &keys::ToggleZoom, _, cx| this.panes.update(cx, |p, cx| p.toggle_zoom(cx))))
            .on_action(cx.listener(|this, _: &keys::Equalize, _, cx| this.panes.update(cx, |p, cx| p.equalize(cx))))
            .on_action(cx.listener(|this, _: &keys::ToggleSidebar, window, cx| this.toggle_sidebar(window, cx)))
            .on_action(cx.listener(|this, _: &keys::FocusFileTree, window, cx| this.focus_tree(window, cx)))
            .on_action(cx.listener(|this, _: &keys::OpenSettings, window, cx| this.open_settings(window, cx)))
            .on_action(cx.listener(|this, _: &keys::RenameTab, window, cx| this.rename_tab(window, cx)))
            .on_action(cx.listener(|this, _: &keys::NewAdminWindow, _, cx| {
                let cwd = this.active_terminal(cx).and_then(|t| t.read(cx).cwd());
                if let Err(e) = crate::admin::open_elevated(cwd.as_deref()) {
                    log::info!("no administrator window: {e}");
                }
            }))
            // (after this window's update ends: the restart goes into every window, this one included)
            .on_action(|_: &keys::Restart, _, cx| cx.defer(|cx| crate::handoff::restart(false, cx)))
            .on_action(|_: &keys::RestartToUpdate, _, cx| cx.defer(|cx| crate::handoff::restart(true, cx)))
            .on_action(cx.listener(|this, _: &keys::OpenExtensions, window, cx| this.open_extensions(window, cx)))
            .on_action(cx.listener(|this, _: &keys::CommandPalette, window, cx| this.toggle_palette(Mode::Commands, window, cx)))
            .on_action(cx.listener(|this, _: &keys::SelectTheme, window, cx| this.toggle_palette(Mode::Themes, window, cx)))
            .on_action(cx.listener(|this, _: &keys::ZoomIn, _, cx| this.zoom(Some(1.), cx)))
            .on_action(cx.listener(|this, _: &keys::ZoomOut, _, cx| this.zoom(Some(-1.), cx)))
            .on_action(cx.listener(|this, _: &keys::ZoomReset, _, cx| this.zoom(None, cx)))
            .on_action(cx.listener(|this, _: &keys::NewWindow, _, cx| {
                let cwd = this.active_terminal(cx).and_then(|t| t.read(cx).cwd());
                crate::open_main_window(Start::Folder(cwd), cx);
            }))
            // terminal actions from the palette while a page has the keyboard: the active terminal does them
            .on_action(cx.listener(|this, _: &inal_term::actions::Find, window, cx| this.with_terminal(window, cx, |t, cx| t.toggle_find(cx))))
            .on_action(cx.listener(|this, _: &inal_term::actions::Clear, window, cx| this.with_terminal(window, cx, |t, cx| t.clear(cx))))
            .on_action(cx.listener(|this, _: &inal_term::actions::Restart, window, cx| this.with_terminal(window, cx, |t, cx| t.restart(cx))))
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
                if this.resizing_sidebar {
                    if e.pressed_button != Some(MouseButton::Left) {
                        this.resizing_sidebar = false;
                        this.state.save();
                    } else {
                        this.state.sidebar_width = f32::from(e.position.x).clamp(SIDEBAR_MIN, SIDEBAR_MAX);
                    }
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.resizing_sidebar {
                        this.resizing_sidebar = false;
                        this.state.save();
                        cx.notify();
                    }
                }),
            )
            .child(title_bar)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .when(sidebar_w > 0.5, |d| {
                        d.child(
                            div()
                                .w(px(sidebar_w))
                                .h_full()
                                .flex_none()
                                .overflow_hidden()
                                .bg(p.sidebar_bg)
                                .child(
                                    // the tree keeps its width and slides in from the left as the sidebar opens
                                    div()
                                        .relative()
                                        .left(px(sidebar_w - self.state.sidebar_width))
                                        .w(px(self.state.sidebar_width))
                                        .h_full()
                                        .opacity(sidebar_fade)
                                        .child(self.tree.clone()),
                                ),
                        )
                        .child(
                            div()
                                .id("sidebar-resize")
                                .w(px(5.))
                                .h_full()
                                .flex_none()
                                .flex()
                                .justify_center()
                                .cursor_col_resize()
                                .group("sidebar-resize")
                                .child(divider_v(cx).group_hover("sidebar-resize", |s| s.bg(p.accent)))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.resizing_sidebar = true;
                                        cx.notify();
                                    }),
                                )
                                .on_click(cx.listener(|this, e: &ClickEvent, _, cx| {
                                    // a double-click puts the width back
                                    if e.click_count() == 2 {
                                        this.state.sidebar_width = state::DEFAULT_SIDEBAR;
                                        this.state.save();
                                        cx.notify();
                                    }
                                })),
                        )
                    })
                    .child(div().flex_1().min_w_0().h_full().child(self.panes.clone())),
            )
            .child(status_bar)
            .when_some(menu, |d, m| d.child(m))
            .when_some(self.palette.clone(), |d, palette| d.child(palette))
    }
}

impl Workspace {
    /// Alt+arrow: the pane that way, else the key goes on to the terminal (as in Windows Terminal), where Claude Code
    /// and shells have their own uses for it.
    fn focus_or_pass(&mut self, dir: SplitDirection, window: &mut Window, cx: &mut Context<Self>) {
        if !self.panes.update(cx, |p, cx| p.focus_direction(dir, window, cx)) {
            cx.propagate();
        }
    }

    /// Does a terminal action on the active terminal (the keyboard was on a page) and gives it the keyboard.
    fn with_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>, f: impl FnOnce(&mut TerminalView, &mut Context<TerminalView>)) {
        let Some(t) = self.active_terminal(cx) else { return };
        let handle = t.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        t.update(cx, f);
    }
}

impl Workspace {
    /// Flashes the taskbar button until the window comes to the front (rate-limited: a chatty program does not keep
    /// it blinking anew).
    fn flash(&mut self, window: &Window) {
        if self.last_flash.is_some_and(|t| t.elapsed() < Duration::from_secs(3)) {
            return;
        }
        self.last_flash = Some(Instant::now());
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::{FLASHW_TIMERNOFG, FLASHW_TRAY, FLASHWINFO, FlashWindowEx};
            let hwnd = hwnd_of(window);
            if hwnd != 0 {
                let info = FLASHWINFO {
                    cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
                    hwnd: HWND(hwnd as *mut _),
                    dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
                    uCount: 0,
                    dwTimeout: 0,
                };
                unsafe {
                    let _ = FlashWindowEx(&info);
                }
            }
        }
        #[cfg(not(windows))]
        let _ = window;
    }
}

/// The window's HWND (0 elsewhere or without one).
pub fn hwnd_of(window: &Window) -> isize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
        _ => 0,
    }
}
