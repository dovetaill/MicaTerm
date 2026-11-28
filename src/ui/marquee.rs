//! Rectangle selection shared by the host vault and remote file list.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use gpui_kit::{
    App, Bounds, Context, Div, Entity, InteractiveElement as _, Modifiers, MouseButton,
    MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, Point, ScrollHandle, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window,
    base::ElementExt as _,
    canvas,
    component::{
        ActiveTheme as _,
        scroll::{AutoScroll, ScrollableElement as _},
    },
    div, px,
};

use super::selection::{ListSelection, MarqueeModifierMode};

pub(crate) trait MarqueeHost: Sized + 'static {
    fn marquee_selection(&mut self) -> (&mut MarqueeState, &mut ListSelection);
}

struct Press {
    window_start: Point<Pixels>,
    anchor: Point<Pixels>,
    pointer: Point<Pixels>,
    base: ListSelection,
    mode: MarqueeModifierMode,
    // Set on crossing the threshold. The timer reuses the same visual order.
    active_order: Option<Rc<[String]>>,
}

pub type MarqueeItemBounds = Rc<RefCell<Vec<(String, Bounds<Pixels>)>>>;

#[derive(Default)]
pub struct MarqueeState {
    pub scroll_handle: ScrollHandle,
    pub item_bounds: MarqueeItemBounds,
    pub viewport_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    // Item bounds belong to the last prepaint, even between two scroll ticks.
    painted_offset: Rc<Cell<Point<Pixels>>>,
    press: Option<Press>,
    suppress_next_click: Cell<bool>,
    auto_scroll: AutoScroll,
}

impl MarqueeState {
    pub(crate) fn item_prepaint(
        &self,
        id: String,
    ) -> impl FnOnce(Bounds<Pixels>, &mut Window, &mut App) + use<> {
        let items = self.item_bounds.clone();
        move |bounds, _, _| items.borrow_mut().push((id, bounds))
    }

    pub fn begin_press(
        &mut self,
        pt: Point<Pixels>,
        modifiers: Modifiers,
        selection: &ListSelection,
    ) {
        self.cancel();
        if let Some(vp) = self.viewport_bounds.get() {
            self.press = Some(Press {
                window_start: pt,
                anchor: pt - vp.origin - self.scroll_handle.offset(),
                pointer: pt,
                base: selection.clone(),
                mode: modifiers.into(),
                active_order: None,
            });
        }
    }

    fn content_rect(&self, press: &Press, vp: Bounds<Pixels>) -> Bounds<Pixels> {
        let tip = press.pointer - vp.origin - self.scroll_handle.offset();
        Bounds::from_corners(press.anchor.min(&tip), press.anchor.max(&tip))
    }

    fn apply_hits(&self, selection: &mut ListSelection) {
        let Some(press) = &self.press else { return };
        let (Some(order), Some(vp)) = (&press.active_order, self.viewport_bounds.get()) else {
            return;
        };
        let rect = self.content_rect(press, vp);
        let painted_origin = vp.origin + self.painted_offset.get();
        let hits: Vec<_> = self
            .item_bounds
            .borrow()
            .iter()
            .filter(|(_, bounds)| rect.intersects(&(*bounds - painted_origin)))
            .map(|(id, _)| id.clone())
            .collect();
        selection.apply_marquee(&press.base, order, &hits, press.mode);
    }

    fn drag_to(
        &mut self,
        pt: Point<Pixels>,
        order: &Rc<[String]>,
        selection: &mut ListSelection,
    ) -> bool {
        let Some(press) = &mut self.press else {
            return false;
        };
        if press.active_order.is_none() && (pt - press.window_start).magnitude() < 5.0 {
            return false;
        }
        press.pointer = pt;
        press.active_order = Some(order.clone());
        self.suppress_next_click.set(true);
        self.apply_hits(selection);
        true
    }

    pub(crate) fn update_move<T: MarqueeHost>(
        &mut self,
        pt: Point<Pixels>,
        order: &Rc<[String]>,
        selection: &mut ListSelection,
        cx: &mut Context<T>,
    ) {
        if !self.drag_to(pt, order, selection) {
            return;
        }
        let delta = self
            .viewport_bounds
            .get()
            .and_then(|vp| AutoScroll::compute_delta(pt.y, vp));
        self.auto_scroll.set(delta, cx, |dy, host, cx| {
            let (state, selection) = host.marquee_selection();
            let offset = state.scroll_handle.offset();
            let y = (offset.y - dy).clamp(-state.scroll_handle.max_offset().y, px(0.0));
            if y == offset.y {
                state.auto_scroll.stop();
            } else {
                state.scroll_handle.set_offset(gpui_kit::point(offset.x, y));
                state.apply_hits(selection);
                cx.notify();
            }
        });
        cx.notify();
    }

    pub fn end_press(&mut self) {
        if self.press.take().is_some() {
            self.auto_scroll.stop();
        }
    }

    pub fn cancel(&mut self) {
        self.end_press();
        self.suppress_next_click.set(false);
    }

    pub fn consume_post_drag_click(&self) -> bool {
        self.suppress_next_click.replace(false)
    }

    pub(crate) fn viewport<T: MarqueeHost>(
        &self,
        scroll: Stateful<Div>,
        owner: Entity<T>,
        order: Rc<[String]>,
        cx: &App,
    ) -> Div {
        let vp_cell = self.viewport_bounds.clone();
        let painted_offset = self.painted_offset.clone();
        let handle = self.scroll_handle.clone();
        let down = owner.clone();
        let up = owner.clone();
        let release_order = order.clone();
        let overlay = self.press.as_ref().and_then(|press| {
            press.active_order.as_ref()?;
            let vp = self.viewport_bounds.get()?;
            let local = Bounds::new(Point::default(), vp.size);
            let rect = (self.content_rect(press, vp) + handle.offset()).intersect(&local);
            let primary = cx.theme().primary;
            Some(
                div()
                    .absolute()
                    .left(rect.origin.x)
                    .top(rect.origin.y)
                    .w(rect.size.width)
                    .h(rect.size.height)
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(primary.opacity(0.78))
                    .bg(primary.opacity(0.12)),
            )
        });
        // Keep the capture listener mounted: move/up can arrive before the first
        // redraw after mouse-down. Only a press on the scroll area arms it.
        let tracker = canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _, cx| {
                    if phase.capture() && ev.pressed_button == Some(MouseButton::Left) {
                        owner.update(cx, |host, cx| {
                            let (state, selection) = host.marquee_selection();
                            state.update_move(ev.position, &order, selection, cx);
                        });
                    }
                });
                window.on_mouse_event(move |ev: &MouseUpEvent, phase, _, cx| {
                    if phase.capture() && ev.button == MouseButton::Left {
                        up.update(cx, |host, cx| {
                            let (state, selection) = host.marquee_selection();
                            if let Some(press) = &state.press {
                                if press.pointer != ev.position {
                                    state.drag_to(ev.position, &release_order, selection);
                                }
                                state.end_press();
                                cx.notify();
                            }
                        });
                    }
                });
            },
        )
        .absolute()
        .size(px(0.0));

        div()
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .child(
                scroll
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .on_mouse_down(MouseButton::Left, move |ev, _, cx| {
                        down.update(cx, |host, _| {
                            let (state, selection) = host.marquee_selection();
                            state.begin_press(ev.position, ev.modifiers, selection);
                        });
                    }),
            )
            .on_prepaint(move |bounds, _, _| {
                vp_cell.set(Some(bounds));
                painted_offset.set(handle.offset());
            })
            .children(overlay)
            .child(tracker)
            .vertical_scrollbar(&self.scroll_handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{point, size};

    fn pt(x: f32, y: f32) -> Point<Pixels> {
        point(px(x), px(y))
    }

    #[test]
    fn threshold_is_euclidean_and_only_a_completed_drag_suppresses_click() {
        let mut state = MarqueeState::default();
        state
            .viewport_bounds
            .set(Some(Bounds::new(pt(0., 0.), size(px(100.), px(100.)))));
        let mut selection = ListSelection::default();
        let order = Rc::from([String::from("a")]);
        assert!(!state.drag_to(pt(80., 80.), &order, &mut selection));
        state.begin_press(pt(10., 10.), Modifiers::default(), &selection);
        assert!(!state.drag_to(pt(13., 13.), &order, &mut selection));
        state.end_press();
        assert!(!state.consume_post_drag_click());
        state.begin_press(pt(10., 10.), Modifiers::default(), &selection);
        assert!(state.drag_to(pt(13., 14.), &order, &mut selection));
        assert!(state.drag_to(pt(10., 10.), &order, &mut selection));
        state.end_press();
        assert!(state.consume_post_drag_click());
        assert!(!state.consume_post_drag_click());
        state.begin_press(pt(0., 0.), Modifiers::default(), &selection);
        state.drag_to(pt(10., 10.), &order, &mut selection);
        state.cancel();
        assert!(!state.drag_to(pt(20., 20.), &order, &mut selection));
        assert!(!state.consume_post_drag_click());
    }

    #[test]
    fn reverse_drag_keeps_its_content_anchor_across_scroll_and_repaint() {
        let mut state = MarqueeState::default();
        let vp = Bounds::from_corners(pt(30., 20.), pt(150., 120.));
        state.viewport_bounds.set(Some(vp));
        state.scroll_handle.set_offset(pt(0., -90.));
        state.painted_offset.set(pt(0., -90.));
        let order: Rc<[String]> = ["a", "b", "c"].map(String::from).into();
        for (id, y) in order.iter().zip([30., 60., 90.]) {
            state.item_bounds.borrow_mut().push((
                id.clone(),
                Bounds::from_corners(pt(40., y), pt(120., y + 18.)),
            ));
        }
        let mut selection = ListSelection::default();
        state.begin_press(pt(100., 99.), Modifiers::default(), &selection);
        state.drag_to(pt(45., 65.), &order, &mut selection);
        assert_eq!(selection.ordered_selected(&order), order[1..]);
        // One tick upward, with the pointer still and the old frame's window bounds.
        state.scroll_handle.set_offset(pt(0., -55.));
        state.apply_hits(&mut selection);
        assert_eq!(selection.ordered_selected(&order), *order);
        for (_, bounds) in state.item_bounds.borrow_mut().iter_mut() {
            bounds.origin.y += px(35.);
        }
        state.painted_offset.set(state.scroll_handle.offset());
        state.apply_hits(&mut selection);
        assert_eq!(selection.ordered_selected(&order), *order);
        state.drag_to(pt(85., 128.), &order, &mut selection);
        assert_eq!(selection.single_selected(), Some("c"));
    }
}
