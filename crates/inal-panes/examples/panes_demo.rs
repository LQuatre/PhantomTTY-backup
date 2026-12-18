//! A window with a PaneGroup of placeholder items that splits itself on a timer: a quick look at the layout and the
//! motion without the rest of inalterm. `cargo run -p inal-panes --example panes_demo`

use std::time::Duration;

use gpui_kit::*;
use inal_panes::{PaneGroup, PaneItem, SplitDirection};
use inal_ui::look;

struct Demo {
    focus: FocusHandle,
    name: SharedString,
}

impl Focusable for Demo {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Demo {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = inal_ui::Theme::get(cx);
        let focused = self.focus.is_focused(window);
        div()
            .track_focus(&self.focus)
            .size_full()
            .p(px(12.))
            .bg(theme.terminal_background())
            .text_color(theme.terminal.foreground)
            .font_family(theme.fonts.mono_family.clone())
            .text_size(px(13.))
            .child(format!("PS C:\\> {}{}", self.name, if focused { " _" } else { "" }))
    }
}

struct Item(Entity<Demo>);

impl PaneItem for Item {
    fn view(&self) -> AnyView {
        self.0.clone().into()
    }
    fn title(&self, cx: &App) -> SharedString {
        self.0.read(cx).name.clone()
    }
    fn icon(&self, _: &App) -> Option<SharedString> {
        Some(inal_ui::icons::names::TERMINAL.path())
    }
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.0.read(cx).focus.clone()
    }
}

fn item(name: &str, cx: &mut App) -> Box<dyn PaneItem> {
    let name: SharedString = name.to_string().into();
    Box::new(Item(cx.new(|cx| Demo { focus: cx.focus_handle(), name })))
}

struct Root {
    panes: Entity<PaneGroup>,
}

impl Render for Root {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *inal_ui::Theme::get(cx).palette();
        div().size_full().bg(p.window_bg).p(px(8.)).child(self.panes.clone())
    }
}

fn main() {
    let first = look::watch::read_now(None);
    gpui_kit::application().with_assets(gpui_kit::assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        inal_ui::theme::init(&first, look::is_dark(cx.window_appearance()), cx);
        let bounds = Bounds::centered(None, size(px(1100.), px(680.)), cx);
        cx.open_window(WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() }, |window, cx| {
            let first = item("pwsh", cx);
            let panes = cx.new(|cx| PaneGroup::new(first, window, cx));
            let root = cx.new(|_| Root { panes: panes.clone() });
            let steps = std::env::args().nth(1).and_then(|s| s.parse::<usize>().ok()).unwrap_or(5);
            window
                .spawn(cx, async move |cx| {
                    for step in 0..steps {
                        cx.background_executor().timer(Duration::from_millis(700)).await;
                        let panes = panes.clone();
                        cx.update(|window, cx| {
                            panes.update(cx, |p, cx| match step {
                                0 => p.split(SplitDirection::Right, item("cmd", cx), window, cx),
                                1 => p.split(SplitDirection::Down, item("bash", cx), window, cx),
                                2 => p.add_tab(item("wsl: Ubuntu", cx), window, cx),
                                3 => {
                                    p.focus_direction(SplitDirection::Left, window, cx);
                                }
                                4 => p.add_tab(item("node", cx), window, cx),
                                5 => p.toggle_zoom(cx),
                                6 => p.toggle_zoom(cx),
                                7 => p.close_active(window, cx),
                                _ => {}
                            })
                        })
                        .ok();
                    }
                })
                .detach();
            root
        })
        .detach();
        cx.activate(true);
    });
}
