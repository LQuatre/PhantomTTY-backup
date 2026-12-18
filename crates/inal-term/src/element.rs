//! `TerminalElement`: draws a prepared frame. Backgrounds as merged rectangles, text as shaped runs (shaped once per
//! change and kept), box drawing as rectangles on the pixel grid, then selection, matches, the cursor, the IME text,
//! the scrollbar and the bell flash. It also routes the mouse to the view and registers the IME input handler.

use std::rc::Rc;

use gpui_kit::*;

use crate::boxdraw::{self, Corner, Powerline, Shape};
use crate::layout::{Bg, ShapeCell};
use crate::view::TerminalView;

/// A shaped run at its cell.
pub(crate) struct ShapedRun {
    pub row: u16,
    pub col: u16,
    pub line: ShapedLine,
}

/// The grid laid out and shaped, kept until the content, the offset or the metrics change.
pub(crate) struct FrameCache {
    pub key: (u64, usize, usize, usize, u32, u32, u32),
    pub runs: Vec<ShapedRun>,
    pub bgs: Vec<Bg>,
    pub shapes: Vec<ShapeCell>,
    /// A light line's thickness in pixels.
    pub light: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CursorKind {
    Block,
    Hollow,
    Beam,
    Underline,
}

pub(crate) struct CursorPaint {
    pub bounds: Bounds<Pixels>,
    pub kind: CursorKind,
    pub color: Hsla,
    pub text_color: Hsla,
    pub alpha: f32,
    /// The character under a block cursor, drawn again in the cursor's text colour (text, bold, italic).
    pub ch: Option<(String, bool, bool)>,
}

/// One frame's drawing, made by `TerminalView::prepare_frame`.
pub(crate) struct Frame {
    pub bounds: Bounds<Pixels>,
    pub origin: Point<Pixels>,
    pub cell: Size<Pixels>,
    pub scale: f32,
    pub font_size: Pixels,
    pub fonts: [Font; 4],
    pub cache: Option<Rc<FrameCache>>,
    pub selection: Vec<(u16, u16, u16)>,
    pub selection_color: Hsla,
    pub matches: Vec<(u16, u16, u16, bool)>,
    pub match_color: Hsla,
    pub current_match_color: Hsla,
    pub link: Vec<(u16, u16, u16)>,
    pub link_color: Hsla,
    pub cursor: Option<CursorPaint>,
    pub ime: Option<(String, Point<Pixels>)>,
    pub scrollbar: Option<(Bounds<Pixels>, Hsla)>,
    pub bell: f32,
    pub visual_effect: u8,
    pub foreground: Hsla,
    pub background: Hsla,
    pub mouse_cursor: CursorStyle,
}

/// Frame timing for `RUST_LOG=inal_term::frame=debug`: prepare (under and after the terminal lock) and paint times,
/// summed over two seconds on the UI thread.
pub(crate) mod stats {
    use std::cell::RefCell;
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct Acc {
        since: Option<Instant>,
        frames: u32,
        rebuilds: u32,
        prepare: Duration,
        locked: Duration,
        paint: Duration,
        worst: Duration,
    }

    thread_local!(static ACC: RefCell<Acc> = RefCell::new(Acc::default()));

    pub fn enabled() -> bool {
        log::log_enabled!(target: "inal_term::frame", log::Level::Debug)
    }

    pub fn prepared(total: Duration, locked: Duration, rebuilt: bool) {
        ACC.with_borrow_mut(|a| {
            a.prepare += total;
            a.locked += locked;
            a.rebuilds += rebuilt as u32;
            a.worst = a.worst.max(total);
        });
    }

    pub fn painted(paint: Duration) {
        ACC.with_borrow_mut(|a| {
            a.frames += 1;
            a.paint += paint;
            let now = Instant::now();
            let since = *a.since.get_or_insert(now);
            if now - since >= Duration::from_secs(2) {
                let n = a.frames.max(1) as f64;
                let ms = |d: Duration| d.as_secs_f64() * 1000.0;
                log::debug!(
                    target: "inal_term::frame",
                    "{} frames in {:.1}s ({} layouts): prepare {:.2} ms avg ({:.2} under the lock), paint {:.2} ms avg, worst prepare {:.2} ms",
                    a.frames,
                    (now - since).as_secs_f64(),
                    a.rebuilds,
                    ms(a.prepare) / n,
                    ms(a.locked) / n,
                    ms(a.paint) / n,
                    ms(a.worst)
                );
                *a = Acc { since: Some(now), ..Acc::default() };
            }
        });
    }
}

pub(crate) struct TerminalElement {
    view: Entity<TerminalView>,
    focus: FocusHandle,
}

impl TerminalElement {
    pub fn new(view: Entity<TerminalView>, focus: FocusHandle) -> Self {
        Self { view, focus }
    }
}

pub(crate) struct Prepaint {
    frame: Frame,
    hitbox: Hitbox,
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    type PrepaintState = Prepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Prepaint {
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let frame = self.view.update(cx, |view, cx| view.prepare_frame(bounds, window, cx));
        Prepaint { frame, hitbox }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        pre: &mut Prepaint,
        window: &mut Window,
        cx: &mut App,
    ) {
        let frame = &pre.frame;
        window.set_cursor_style(frame.mouse_cursor, &pre.hitbox);
        self.register_mouse(&pre.hitbox, window);
        window.handle_input(&self.focus, ElementInputHandler::new(bounds, self.view.clone()), cx);

        let timed = stats::enabled().then(std::time::Instant::now);
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            paint_frame(frame, window, cx);
        });
        if let Some(t) = timed {
            stats::painted(t.elapsed());
        }
    }
}

impl TerminalElement {
    fn register_mouse(&self, hitbox: &Hitbox, window: &mut Window) {
        let view = self.view.clone();
        let hb = hitbox.clone();
        window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && hb.is_hovered(window) {
                view.update(cx, |v, cx| v.mouse_down(e, window, cx));
            }
        });
        let view = self.view.clone();
        let hb = hitbox.clone();
        window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                let hovered = hb.is_hovered(window);
                // moves elsewhere matter only while a drag that started here goes on
                if hovered || e.pressed_button.is_some() {
                    view.update(cx, |v, cx| v.mouse_move(e, hovered, window, cx));
                }
            }
        });
        let view = self.view.clone();
        window.on_mouse_event(move |e: &MouseUpEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                view.update(cx, |v, cx| v.mouse_up(e, window, cx));
            }
        });
        let view = self.view.clone();
        let hb = hitbox.clone();
        window.on_mouse_event(move |e: &ScrollEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && hb.should_handle_scroll(window) {
                view.update(cx, |v, cx| v.scroll_wheel(e, window, cx));
                cx.stop_propagation();
            }
        });
        let view = self.view.clone();
        window.on_modifiers_changed(move |e: &ModifiersChangedEvent, window, cx| {
            view.update(cx, |v, cx| v.modifiers_changed(e.modifiers, window, cx));
        });
    }
}

/// Rounds to the device pixel grid.
fn snap(v: f32, scale: f32) -> f32 {
    (v * scale).round() / scale
}

/// The cells (`row`, `col`, `cells`) as a rectangle whose edges sit on device pixels, so neighbours meet exactly.
fn cell_rect(f: &Frame, row: u16, col: u16, cells: u16) -> Bounds<Pixels> {
    let (cw, lh) = (f32::from(f.cell.width), f32::from(f.cell.height));
    let (ox, oy) = (f32::from(f.origin.x), f32::from(f.origin.y));
    let x0 = snap(ox + col as f32 * cw, f.scale);
    let x1 = snap(ox + (col + cells) as f32 * cw, f.scale);
    let y0 = snap(oy + row as f32 * lh, f.scale);
    let y1 = snap(oy + (row + 1) as f32 * lh, f.scale);
    Bounds { origin: point(px(x0), px(y0)), size: size(px(x1 - x0), px(y1 - y0)) }
}

fn paint_frame(f: &Frame, window: &mut Window, cx: &mut App) {
    let Some(cache) = &f.cache else { return };

    for bg in &cache.bgs {
        window.paint_quad(fill(cell_rect(f, bg.row, bg.col, bg.cells), bg.color));
    }
    for &(row, col, cells) in &f.selection {
        window.paint_quad(fill(cell_rect(f, row, col, cells), f.selection_color));
    }
    for &(row, col, cells, current) in &f.matches {
        let color = if current { f.current_match_color } else { f.match_color };
        window.paint_quad(quad(cell_rect(f, row, col, cells), px(2.0), color, px(0.0), transparent_black(), BorderStyle::default()));
    }

    paint_shapes(f, cache, window);

    let lh = f.cell.height;
    for run in &cache.runs {
        let origin = point(f.origin.x + f.cell.width * run.col as f32, f.origin.y + lh * run.row as f32);
        let _ = run.line.paint(origin, lh, TextAlign::Left, None, window, cx);
    }

    for &(row, col, cells) in &f.link {
        let r = cell_rect(f, row, col, cells);
        let t = px(cache.light.max(1.0));
        window.paint_quad(fill(Bounds { origin: point(r.left(), r.bottom() - t - px(1.0)), size: size(r.size.width, t) }, f.link_color));
    }

    if let Some(c) = &f.cursor {
        paint_cursor(f, c, cache.light, window, cx);
    }

    if let Some((text, at)) = &f.ime {
        let run = TextRun {
            len: text.len(),
            font: f.fonts[0].clone(),
            color: f.foreground,
            background_color: None,
            underline: Some(UnderlineStyle { thickness: px(1.0), color: Some(f.foreground), wavy: false }),
            strikethrough: None,
        };
        let line = window.text_system().shape_line(text.clone().into(), f.font_size, &[run], None);
        let bounds = Bounds { origin: *at, size: size(line.width, lh) };
        window.paint_quad(fill(bounds, f.background));
        let _ = line.paint(*at, lh, TextAlign::Left, None, window, cx);
    }

    if let Some((thumb, color)) = f.scrollbar {
        window.paint_quad(quad(thumb, thumb.size.width / 2.0, color, px(0.0), transparent_black(), BorderStyle::default()));
    }

    if f.bell > 0.0 {
        window.paint_quad(fill(f.bounds, Hsla { a: 0.07 * f.bell, ..f.foreground }));
    }

    // CRT Scanlines overlay (Ghostty shader style: 0 MB extra RAM, painted directly via GPU quads every 3 device pixels)
    if (f.visual_effect & 2) != 0 {
        let step = (3.0 / f.scale).max(1.5);
        let h_line = (1.0 / f.scale).max(0.75);
        let mut y = f32::from(f.bounds.top());
        let bottom = f32::from(f.bounds.bottom());
        let scan_col = Hsla { h: 0.0, s: 0.0, l: 0.0, a: 0.14 };
        while y < bottom {
            window.paint_quad(fill(
                Bounds { origin: point(f.bounds.left(), px(y)), size: size(f.bounds.size.width, px(h_line)) },
                scan_col,
            ));
            y += step;
        }
    }
}

fn paint_cursor(f: &Frame, c: &CursorPaint, light: f32, window: &mut Window, cx: &mut App) {
    if c.alpha <= 0.0 {
        return;
    }
    let color = Hsla { a: c.color.a * c.alpha, ..c.color };
    let b = c.bounds;
    // Neon Cursor Glow (Ghostty cursor-glow shader style: soft concentric GPU halo around the cursor)
    if (f.visual_effect & 1) != 0 {
        for (pad, alpha_mul, radius) in [(8.0, 0.08, 9.0), (4.0, 0.16, 5.5), (1.5, 0.28, 3.0)] {
            let glow_b = Bounds {
                origin: point(b.origin.x - px(pad), b.origin.y - px(pad * 0.7)),
                size: size(b.size.width + px(pad * 2.0), b.size.height + px(pad * 1.4)),
            };
            let glow_c = Hsla { a: (c.color.a * c.alpha * alpha_mul).clamp(0.0, 1.0), ..c.color };
            window.paint_quad(quad(glow_b, px(radius), glow_c, px(0.0), transparent_black(), BorderStyle::default()));
        }
    }
    let thin = px(snap((light * 2.0).max(2.0), f.scale));
    match c.kind {
        CursorKind::Block => {
            window.paint_quad(quad(b, px(1.5), color, px(0.0), transparent_black(), BorderStyle::default()));
            if let Some((text, bold, italic)) = &c.ch {
                let font = f.fonts[*bold as usize + 2 * *italic as usize].clone();
                let run = TextRun {
                    len: text.len(),
                    font,
                    color: Hsla { a: c.alpha, ..c.text_color },
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let line = window.text_system().shape_line(text.clone().into(), f.font_size, &[run], None);
                // clipped to the cursor, so a gliding cursor reveals the letter as it arrives
                window.with_content_mask(Some(ContentMask { bounds: b }), |window| {
                    let at = point(
                        f.origin.x + f.cell.width * ((f32::from(b.origin.x - f.origin.x) / f32::from(f.cell.width)).round()),
                        b.origin.y,
                    );
                    let _ = line.paint(at, f.cell.height, TextAlign::Left, None, window, cx);
                });
            }
        }
        CursorKind::Hollow => {
            window.paint_quad(quad(b, px(1.5), transparent_black(), px(1.0), color, BorderStyle::default()));
        }
        CursorKind::Beam => {
            window.paint_quad(quad(
                Bounds { origin: b.origin, size: size(thin, b.size.height) },
                px(1.0),
                color,
                px(0.0),
                transparent_black(),
                BorderStyle::default(),
            ));
        }
        CursorKind::Underline => {
            window.paint_quad(fill(Bounds { origin: point(b.left(), b.bottom() - thin), size: size(b.size.width, thin) }, color));
        }
    }
}

fn paint_shapes(f: &Frame, cache: &FrameCache, window: &mut Window) {
    if cache.shapes.is_empty() {
        return;
    }
    let scale = f.scale;
    let (cw, lh) = (f32::from(f.cell.width), f32::from(f.cell.height));
    let (ox, oy) = (f32::from(f.origin.x), f32::from(f.origin.y));
    let light = (cache.light * scale).round().max(1.0) / scale;
    let mut rects: Vec<(boxdraw::Rect, u32)> = Vec::with_capacity(cache.shapes.len() * 2);
    let mut colors: Vec<Hsla> = Vec::new();
    let key_of = |c: Hsla, colors: &mut Vec<Hsla>| -> u32 {
        if let Some(i) = colors.iter().position(|x| *x == c) {
            i as u32
        } else {
            colors.push(c);
            (colors.len() - 1) as u32
        }
    };
    let snap_s = |v: f32| snap(v, scale);
    for s in &cache.shapes {
        let x = snap_s(ox + s.col as f32 * cw);
        let x1 = snap_s(ox + (s.col + 1) as f32 * cw);
        let y = snap_s(oy + s.row as f32 * lh);
        let y1 = snap_s(oy + (s.row + 1) as f32 * lh);
        let (w, h) = (x1 - x, y1 - y);
        match s.shape {
            Shape::Lines(arms) => {
                let key = key_of(s.color, &mut colors);
                let mut one = Vec::with_capacity(4);
                boxdraw::line_rects(arms, x, y, w, h, light, snap_s, &mut one);
                rects.extend(one.into_iter().map(|r| (r, key)));
            }
            Shape::Blocks(parts) => {
                let key = key_of(s.color, &mut colors);
                for &(a, b, c, d) in parts {
                    rects.push(((snap_s(x + a * w), snap_s(y + b * h), snap_s(x + c * w), snap_s(y + d * h)), key));
                }
            }
            Shape::Shade(alpha) => {
                window.paint_quad(fill(bounds_of((x, y, x1, y1)), Hsla { a: s.color.a * alpha, ..s.color }));
            }
            Shape::Arc(corner) => paint_arc(corner, x, y, w, h, light, s.color, window),
            Shape::Powerline(p) => paint_powerline(p, x, y, w, h, light, s.color, window),
        }
    }
    boxdraw::merge_rows(&mut rects);
    for (r, key) in rects {
        window.paint_quad(fill(bounds_of(r), colors[key as usize]));
    }
}

fn bounds_of(r: boxdraw::Rect) -> Bounds<Pixels> {
    Bounds { origin: point(px(r.0), px(r.1)), size: size(px((r.2 - r.0).max(0.0)), px((r.3 - r.1).max(0.0))) }
}

/// A rounded corner (╭╮╯╰): straight from the cell's edges to a quarter curve around the centre.
#[allow(clippy::too_many_arguments)]
fn paint_arc(corner: Corner, x: f32, y: f32, w: f32, h: f32, light: f32, color: Hsla, window: &mut Window) {
    let (mx, my) = (x + w / 2.0, y + h / 2.0);
    let r = (w.min(h) / 2.0).max(1.0);
    let (vy_end, hx_end, from_v, to_h) = match corner {
        Corner::DownRight => (y + h, x + w, (mx, my + r), (mx + r, my)),
        Corner::DownLeft => (y + h, x, (mx, my + r), (mx - r, my)),
        Corner::UpLeft => (y, x, (mx, my - r), (mx - r, my)),
        Corner::UpRight => (y, x + w, (mx, my - r), (mx + r, my)),
    };
    let mut b = PathBuilder::stroke(px(light));
    b.move_to(point(px(mx), px(vy_end)));
    b.line_to(point(px(from_v.0), px(from_v.1)));
    b.curve_to(point(px(to_h.0), px(to_h.1)), point(px(mx), px(my)));
    b.line_to(point(px(hx_end), px(my)));
    if let Ok(path) = b.build() {
        window.paint_path(path, color);
    }
}

/// Powerline separators filling the whole cell, so they meet the coloured blocks beside them.
#[allow(clippy::too_many_arguments)]
fn paint_powerline(p: Powerline, x: f32, y: f32, w: f32, h: f32, light: f32, color: Hsla, window: &mut Window) {
    let pt = |a: f32, b: f32| point(px(a), px(b));
    let (x1, y1, my) = (x + w, y + h, y + h / 2.0);
    let path = match p {
        Powerline::RightSolid | Powerline::LeftSolid => {
            let mut b = PathBuilder::fill();
            if p == Powerline::RightSolid {
                b.move_to(pt(x, y));
                b.line_to(pt(x1, my));
                b.line_to(pt(x, y1));
            } else {
                b.move_to(pt(x1, y));
                b.line_to(pt(x, my));
                b.line_to(pt(x1, y1));
            }
            b.close();
            b.build()
        }
        Powerline::RightThin | Powerline::LeftThin => {
            let mut b = PathBuilder::stroke(px(light));
            if p == Powerline::RightThin {
                b.move_to(pt(x, y));
                b.line_to(pt(x1, my));
                b.line_to(pt(x, y1));
            } else {
                b.move_to(pt(x1, y));
                b.line_to(pt(x, my));
                b.line_to(pt(x1, y1));
            }
            b.build()
        }
        Powerline::RightRound | Powerline::LeftRound => {
            let mut b = PathBuilder::fill();
            if p == Powerline::RightRound {
                b.move_to(pt(x, y));
                b.curve_to(pt(x1, my), pt(x1, y));
                b.curve_to(pt(x, y1), pt(x1, y1));
            } else {
                b.move_to(pt(x1, y));
                b.curve_to(pt(x, my), pt(x, y));
                b.curve_to(pt(x1, y1), pt(x, y1));
            }
            b.close();
            b.build()
        }
    };
    if let Ok(path) = path {
        window.paint_path(path, color);
    }
}
