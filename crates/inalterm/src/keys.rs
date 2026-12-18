//! The app's actions and their default keys (Windows Terminal and VS Code habits). They live in the "Workspace" key
//! context (the main window's root), so a focused terminal still gets every key that is not bound here. Ctrl+W is the
//! shell's (delete a word) while a terminal has the keyboard, and closes a page tab elsewhere.

use gpui_kit::{App, KeyBinding, NoAction};

gpui_kit::actions!(
    inalterm,
    [
        NewTab,
        NewWslTab,
        CycleVisualEffect,
        NewWindow,
        ClosePane,
        CloseSplit,
        SplitRight,
        SplitDown,
        SplitLeft,
        SplitUp,
        FocusLeft,
        FocusRight,
        FocusUp,
        FocusDown,
        NextTab,
        PrevTab,
        Tab1,
        Tab2,
        Tab3,
        Tab4,
        Tab5,
        Tab6,
        Tab7,
        Tab8,
        Tab9,
        MoveTabLeft,
        MoveTabRight,
        ToggleZoom,
        Equalize,
        ToggleSidebar,
        FocusFileTree,
        OpenSettings,
        OpenExtensions,
        CommandPalette,
        SelectTheme,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        Quit,
        /// Gives the active tab a name of its own.
        RenameTab,
        /// Opens a window whose shells run as administrator (Windows asks first).
        NewAdminWindow,
        /// Restarts inalterm; running programs keep running.
        Restart,
        /// Applies the downloaded update and restarts; running programs keep running.
        RestartToUpdate,
    ]
);

pub const CONTEXT: &str = "Workspace";

pub fn bind_keys(cx: &mut App) {
    let c = Some(CONTEXT);
    cx.bind_keys([
        KeyBinding::new("ctrl-shift-t", NewTab, c),
        KeyBinding::new("ctrl-shift-u", NewWslTab, c),
        KeyBinding::new("ctrl-shift-g", CycleVisualEffect, c),
        KeyBinding::new("ctrl-shift-n", NewWindow, c),
        KeyBinding::new("ctrl-shift-w", ClosePane, c),
        KeyBinding::new("ctrl-w", ClosePane, c),
        // Windows Terminal + Ghostty split shortcuts
        KeyBinding::new("alt-shift-=", SplitRight, c),
        KeyBinding::new("alt-shift-+", SplitRight, c),
        KeyBinding::new("alt-+", SplitRight, c),
        KeyBinding::new("ctrl-shift-o", SplitRight, c),
        KeyBinding::new("alt-shift--", SplitDown, c),
        KeyBinding::new("alt-shift-_", SplitDown, c),
        KeyBinding::new("alt-_", SplitDown, c),
        KeyBinding::new("alt-shift-d", SplitDown, c),
        KeyBinding::new("ctrl-shift-d", SplitRight, c),
        KeyBinding::new("alt-left", FocusLeft, c),
        KeyBinding::new("alt-right", FocusRight, c),
        KeyBinding::new("alt-up", FocusUp, c),
        KeyBinding::new("alt-down", FocusDown, c),
        KeyBinding::new("ctrl-tab", NextTab, c),
        KeyBinding::new("ctrl-shift-tab", PrevTab, c),
        KeyBinding::new("ctrl-pagedown", NextTab, c),
        KeyBinding::new("ctrl-pageup", PrevTab, c),
        KeyBinding::new("ctrl-1", Tab1, c),
        KeyBinding::new("ctrl-2", Tab2, c),
        KeyBinding::new("ctrl-3", Tab3, c),
        KeyBinding::new("ctrl-4", Tab4, c),
        KeyBinding::new("ctrl-5", Tab5, c),
        KeyBinding::new("ctrl-6", Tab6, c),
        KeyBinding::new("ctrl-7", Tab7, c),
        KeyBinding::new("ctrl-8", Tab8, c),
        KeyBinding::new("ctrl-9", Tab9, c),
        KeyBinding::new("ctrl-shift-pagedown", MoveTabRight, c),
        KeyBinding::new("ctrl-shift-pageup", MoveTabLeft, c),
        KeyBinding::new("ctrl-shift-enter", ToggleZoom, c),
        KeyBinding::new("ctrl-b", ToggleSidebar, c),
        KeyBinding::new("ctrl-shift-b", ToggleSidebar, c),
        KeyBinding::new("ctrl-shift-e", FocusFileTree, c),
        KeyBinding::new("ctrl-,", OpenSettings, c),
        KeyBinding::new("ctrl-shift-x", OpenExtensions, c),
        KeyBinding::new("ctrl-shift-p", CommandPalette, c),
        KeyBinding::new("f1", CommandPalette, c),
        KeyBinding::new("ctrl-=", ZoomIn, c),
        KeyBinding::new("ctrl-+", ZoomIn, c),
        KeyBinding::new("ctrl-shift-=", ZoomIn, c),
        KeyBinding::new("ctrl--", ZoomOut, c),
        KeyBinding::new("ctrl-0", ZoomReset, c),
    ]);
    // In a terminal these keys belong to the program (a shell, Claude Code): the window's bindings for them stand
    // down there. ctrl-w is the shell's (the exit pill still closes with it); tab and shift-tab complete and cycle
    // modes (gpui-kit's root moves the focus with them); ctrl-c interrupts (the root copies a UI selection with it);
    // ctrl-b backgrounds a command in Claude Code (ctrl-shift-b still toggles the file tree); f1 is a program's help.
    let t = Some(inal_term::KEY_CONTEXT);
    cx.bind_keys(["ctrl-w", "tab", "shift-tab", "ctrl-c", "ctrl-b", "f1"].map(|k| KeyBinding::new(k, NoAction, t)));
}

/// The key text for a binding as shown in tooltips and the palette (gpui's spelling, `widgets::kbd_hint` draws it).
pub mod hints {
    pub const NEW_TAB: &str = "ctrl-shift-t";
    pub const NEW_WSL: &str = "ctrl-shift-u";
    pub const CYCLE_FX: &str = "ctrl-shift-g";
    pub const NEW_WINDOW: &str = "ctrl-shift-n";
    pub const CLOSE: &str = "ctrl-shift-w";
    pub const SPLIT_RIGHT: &str = "alt-shift-=";
    pub const SPLIT_DOWN: &str = "alt-shift--";
    pub const FOCUS_LEFT: &str = "alt-left";
    pub const FOCUS_RIGHT: &str = "alt-right";
    pub const FOCUS_UP: &str = "alt-up";
    pub const FOCUS_DOWN: &str = "alt-down";
    pub const NEXT_TAB: &str = "ctrl-tab";
    pub const PREV_TAB: &str = "ctrl-shift-tab";
    pub const ZOOM: &str = "ctrl-shift-enter";
    pub const TOGGLE_SIDEBAR: &str = "ctrl-shift-b";
    pub const FILE_TREE: &str = "ctrl-shift-e";
    pub const SETTINGS: &str = "ctrl-,";
    pub const EXTENSIONS: &str = "ctrl-shift-x";
    pub const PALETTE: &str = "ctrl-shift-p";
    pub const FONT_BIGGER: &str = "ctrl-=";
    pub const FONT_SMALLER: &str = "ctrl--";
    pub const FONT_RESET: &str = "ctrl-0";
    pub const FIND: &str = "ctrl-shift-f";
    pub const COPY: &str = "ctrl-shift-c";
    pub const PASTE: &str = "ctrl-v";
}
