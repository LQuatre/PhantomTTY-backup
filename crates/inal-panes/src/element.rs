//! The element that places the panes. It lays the split tree out in its own bounds (so a window resize lands in the
//! same frame), lays each item out once at its settled size and clips it to the animated rect, and draws the parts
//! that are not items: the dividers, the active pane's rim, the dimming and the drop highlight. It also handles the
//! divider drags and the press that makes a pane active.

use std::cell::RefCell;
use std::rc::Rc;

use gpui_kit::*;

use crate::tree::{Axis, DividerKey, DividerRect, PaneId, Rect, Tree};
use crate::{DividerDrag, PaneGroup};

/// What the element hands back to the view: its bounds and the size each pane was laid out at.
#[derive(Default)]
pub(crate) struct Geometry {
    pub bounds: Option<Rect>,
    /// Each pane's laid-out rect (origin where it is drawn, size it was laid out at).
    pub sizes: Vec<(PaneId, Rect)>,
}

impl Geometry {
    pub fn size_of(&self, id: PaneId) -> Option<Rect> {
        self.sizes.iter().find(|(p, _)| *p == id).map(|(_, r)| *r)
    }
}

pub(crate) struct PaneChild {
    pub id: PaneId,
    pub element: AnyElement,
    /// 0..1, how much it is dimmed.
    pub dim: f32,
}

#[derive(Clone, Copy)]
pub(crate) struct Chrome {
    /// What shows where an item does not cover its rect (while panes grow and shrink).
    pub bg: Hsla,
    pub divider: Hsla,
    pub accent: Hsla,
    /// The dimming wash at full strength.
    pub dim: Hsla,
}

pub(crate) struct PaneLayoutElement {
    pub view: Entity<PaneGroup>,
    pub tree: Tree,
    pub now: f64,
    pub gap: f32,
    /// In paint order.
    pub children: Vec<PaneChild>,
    /// The zoomed pane, how far it is zoomed (0..1) and whether it is zooming in.
    pub zoom: Option<(PaneId, f32, bool)>,
    /// The rim: on which pane, its offset (x, y, w, h) and its alpha.
    pub rim: Option<(PaneId, [f32; 4], f32)>,
    /// The drop highlight (window coordinates) and its alpha.
    pub overlay: Option<(Rect, f32)>,
    pub glow: Option<(DividerKey, f32)>,
    pub chrome: Chrome,
    pub geom: Rc<RefCell<Geometry>>,
}

pub(crate) struct Prepainted {
    placed: Vec<Option<(Rect, Rect)>>,
    dividers: Rc<Vec<(DividerRect, Hitbox)>>,
    hits: Rc<Vec<(PaneId, Bounds<Pixels>)>>,
    full: Hitbox,
}

impl Element for PaneLayoutElement {
    type RequestLayoutState = ();
    type PrepaintState = Prepainted;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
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
    ) -> Prepainted {
        let rect = to_rect(bounds);
        let layout = self.tree.layout(rect, self.now, self.gap);
        let prev = {
            let mut g = self.geom.borrow_mut();
            g.bounds = Some(rect);
            std::mem::take(&mut g.sizes)
        };
        let zooming = self.zoom.filter(|(_, z, on)| *on || *z > 0.01).map(|(p, _, _)| p);
        let mut sizes = Vec::with_capacity(self.children.len());
        let mut placed = Vec::with_capacity(self.children.len());
        let mut hits = Vec::with_capacity(self.children.len());
        for child in self.children.iter_mut() {
            let Some(pr) = layout.panes.iter().find(|p| p.id == child.id) else {
                placed.push(None);
                continue;
            };
            let mut visible = pr.visible;
            // laid out at its settled size; a closing pane keeps the size it had
            let mut laid = pr.target.or_else(|| prev.iter().find(|(id, _)| *id == child.id).map(|(_, r)| *r)).unwrap_or(visible);
            if let Some((zp, z, on)) = self.zoom
                && zp == child.id
            {
                visible = Rect::lerp(pr.visible, rect, z);
                if on {
                    laid = rect;
                }
            }
            let content = Rect::new(visible.x, visible.y, laid.w, laid.h);
            sizes.push((child.id, content));
            child.element.layout_as_root(
                size(AvailableSpace::Definite(px(laid.w)), AvailableSpace::Definite(px(laid.h))),
                window,
                cx,
            );
            let vb = to_bounds(visible);
            window.with_content_mask(Some(ContentMask { bounds: vb }), |window| {
                child.element.prepaint_at(vb.origin, window, cx);
            });
            placed.push(Some((visible, content)));
            if !pr.closing && zooming.is_none_or(|z| z == child.id) {
                hits.push((child.id, vb));
            }
        }
        // panes not drawn this frame (hidden behind a zoom) keep their last size
        for (id, r) in prev {
            if !sizes.iter().any(|(p, _)| *p == id) && layout.panes.iter().any(|p| p.id == id) {
                sizes.push((id, r));
            }
        }
        self.geom.borrow_mut().sizes = sizes;

        let mut dividers = Vec::new();
        if zooming.is_none() {
            for d in layout.dividers {
                let g = d.gap;
                let hit = match d.axis {
                    Axis::Horizontal => Rect::new(g.x + g.w / 2.0 - 4.0, g.y, 8.0, g.h),
                    Axis::Vertical => Rect::new(g.x, g.y + g.h / 2.0 - 4.0, g.w, 8.0),
                };
                let hb = window.insert_hitbox(to_bounds(hit), HitboxBehavior::BlockMouse);
                dividers.push((d, hb));
            }
        }
        let full = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        Prepainted { placed, dividers: Rc::new(dividers), hits: Rc::new(hits), full }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _: &mut (),
        pre: &mut Prepainted,
        window: &mut Window,
        cx: &mut App,
    ) {
        let ch = self.chrome;
        for (child, placed) in self.children.iter_mut().zip(&pre.placed) {
            let Some((v, c)) = *placed else { continue };
            // where the item does not reach yet (a pane growing past its settled size)
            if c.w < v.w - 0.5 {
                window.paint_quad(fill(to_bounds(Rect::new(v.x + c.w, v.y, v.w - c.w, v.h)), ch.bg));
            }
            if c.h < v.h - 0.5 {
                window.paint_quad(fill(to_bounds(Rect::new(v.x, v.y + c.h, c.w.min(v.w), v.h - c.h)), ch.bg));
            }
            let vb = to_bounds(v);
            window.with_content_mask(Some(ContentMask { bounds: vb }), |window| child.element.paint(window, cx));
            if child.dim > 0.001 {
                window.paint_quad(fill(vb, Hsla { a: ch.dim.a * child.dim, ..ch.dim }));
            }
        }

        // dividers
        let fade = 1.0 - self.zoom.map(|z| z.1).unwrap_or(0.0).clamp(0.0, 1.0);
        let dragging = self.view.read(cx).divider_drag().map(|d| (d.key.clone(), d.axis));
        for (d, hb) in pre.dividers.iter() {
            let g = d.gap;
            let line = |w: f32| match d.axis {
                Axis::Horizontal => Rect::new(g.x + (g.w - w) / 2.0, g.y, w, g.h),
                Axis::Vertical => Rect::new(g.x, g.y + (g.h - w) / 2.0, g.w, w),
            };
            if fade > 0.001 {
                window.paint_quad(fill(to_bounds(line(1.0)), Hsla { a: ch.divider.a * fade, ..ch.divider }));
            }
            let glow = match (&self.glow, &dragging) {
                (_, Some((k, _))) if *k == d.key => 1.0,
                (Some((k, v)), _) if *k == d.key => *v,
                _ => 0.0,
            };
            if glow > 0.001 {
                window.paint_quad(fill(to_bounds(line(6.0)), Hsla { a: 0.16 * glow, ..ch.accent }));
                window.paint_quad(fill(to_bounds(line(1.0 + glow)), Hsla { a: 0.9 * glow, ..ch.accent }));
            }
            window.set_cursor_style(resize_cursor(d.axis), hb);
        }

        // the active pane's rim
        if let Some((pid, off, a)) = self.rim
            && let Some(Some((v, _))) = self.children.iter().position(|c| c.id == pid).map(|i| pre.placed[i])
        {
            let r = Rect::new(v.x + off[0], v.y + off[1], (v.w + off[2]).max(0.0), (v.h + off[3]).max(0.0));
            let outer = Rect::new(r.x - 2.0, r.y - 2.0, r.w + 4.0, r.h + 4.0);
            window.paint_quad(quad(
                to_bounds(outer),
                px(2.),
                transparent_black(),
                px(2.),
                Hsla { a: 0.18 * a, ..ch.accent },
                BorderStyle::Solid,
            ));
            window.paint_quad(quad(
                to_bounds(r),
                px(0.),
                transparent_black(),
                px(1.),
                Hsla { a: 0.75 * a, ..ch.accent },
                BorderStyle::Solid,
            ));
        }

        // the drop highlight
        if let Some((r, a)) = self.overlay {
            if r.w <= 3.0 {
                window.paint_quad(quad(to_bounds(r), px(1.), Hsla { a: 0.95 * a, ..ch.accent }, px(0.), transparent_black(), BorderStyle::Solid));
            } else {
                window.paint_quad(quad(
                    to_bounds(r),
                    px(8.),
                    Hsla { a: 0.15 * a, ..ch.accent },
                    px(1.),
                    Hsla { a: 0.6 * a, ..ch.accent },
                    BorderStyle::Solid,
                ));
                let inner = r.inset(1.0);
                window.paint_quad(quad(
                    to_bounds(Rect::new(inner.x, inner.y, inner.w, (inner.h * 0.5).min(48.0))),
                    Corners { top_left: px(7.), top_right: px(7.), bottom_left: px(0.), bottom_right: px(0.) },
                    Hsla { a: 0.06 * a, ..white() },
                    px(0.),
                    transparent_black(),
                    BorderStyle::Solid,
                ));
            }
        }

        if let Some((_, axis)) = &dragging {
            window.set_cursor_style(resize_cursor(*axis), &pre.full);
        }

        // a press in a pane makes it active (seen first, the item still gets the press)
        let view = self.view.clone();
        let hits = pre.hits.clone();
        let divs = pre.dividers.clone();
        window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Capture || divs.iter().any(|(_, hb)| hb.is_hovered(window)) {
                return;
            }
            if let Some((id, _)) = hits.iter().rev().find(|(_, b)| b.contains(&e.position)) {
                let id = *id;
                view.update(cx, |this, cx| this.pane_pressed(id, window, cx));
            }
        });

        // dividers: press to drag, double-click to even the split
        let view = self.view.clone();
        let divs = pre.dividers.clone();
        window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || e.button != MouseButton::Left {
                return;
            }
            let Some((d, _)) = divs.iter().find(|(_, hb)| hb.is_hovered(window)) else { return };
            if e.click_count >= 2 {
                let path = d.key.path.clone();
                view.update(cx, |this, cx| this.equalize_split(&path, cx));
            } else {
                let drag = DividerDrag { key: d.key.clone(), axis: d.axis, span: d.span };
                view.update(cx, |this, cx| this.start_divider_drag(drag, cx));
            }
            cx.stop_propagation();
        });

        let view = self.view.clone();
        let divs = pre.dividers.clone();
        window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble {
                return;
            }
            if view.read(cx).divider_drag().is_some() {
                if e.pressed_button == Some(MouseButton::Left) {
                    view.update(cx, |this, cx| this.drag_divider(e.position, cx));
                } else {
                    view.update(cx, |this, cx| this.end_divider_drag(cx));
                }
                return;
            }
            let hovered = divs.iter().find(|(_, hb)| hb.is_hovered(window)).map(|(d, _)| d.key.clone());
            if view.read(cx).hovered_divider() != hovered.as_ref() {
                view.update(cx, |this, cx| this.hover_divider(hovered, cx));
            }
        });

        let view = self.view.clone();
        window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
            if phase == DispatchPhase::Bubble && view.read(cx).divider_drag().is_some() {
                view.update(cx, |this, cx| this.end_divider_drag(cx));
            }
        });
    }
}

fn resize_cursor(axis: Axis) -> CursorStyle {
    match axis {
        Axis::Horizontal => CursorStyle::ResizeLeftRight,
        Axis::Vertical => CursorStyle::ResizeUpDown,
    }
}

fn to_rect(b: Bounds<Pixels>) -> Rect {
    Rect::new(f32::from(b.origin.x), f32::from(b.origin.y), f32::from(b.size.width), f32::from(b.size.height))
}

fn to_bounds(r: Rect) -> Bounds<Pixels> {
    Bounds::new(point(px(r.x), px(r.y)), size(px(r.w.max(0.0)), px(r.h.max(0.0))))
}
