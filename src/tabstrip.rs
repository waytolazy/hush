//! The horizontal tab strip that shares the top row with the address bar.

use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::time::Instant;

use block2::RcBlock;
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, NSObjectProtocol, Sel};
use objc2::{AnyThread, define_class, msg_send, sel, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSBezierPath, NSEvent, NSEventModifierFlags, NSGradient, NSGraphicsContext, NSMenu, NSMenuItem,
    NSTrackingArea, NSTrackingAreaOptions, NSView,
};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString, NSTimer};

use crate::ui::{self, c, rect, rgb, rgba};
use crate::window::HushWindow;

/// Width of the soft edge drawn where scrolled-off tabs are cut by the viewport.
const EDGE_FADE: f64 = 18.0;
/// A tab pressed and moved less than this many points is being clicked, not dragged.
const DRAG_SLOP: f64 = 5.0;
/// Seconds between steps of the scroll that runs while a dragged tab is held at an edge.
const AUTOSCROLL_DT: f64 = 1.0 / 60.0;

/// Tab-row geometry without any AppKit types, so the scrolling math can be unit tested.
/// "Content" x is the unscrolled row (tab `i` starts at `i * tab_w`); strip x is what is on
/// screen, so `strip_x = content_x - off` for a row scrolled by `off`.
mod geom {
    pub const TAB_MAX: f64 = 168.0;
    /// Narrowest a tab gets before the row scrolls instead of shrinking further. 80 px keeps the
    /// favicon (10 + 16), the close button (16, 6 from the right edge) and a few title letters.
    /// For scale: Firefox's tabMinWidth is 76 px.
    pub const TAB_MIN: f64 = 80.0;
    pub const PLUS_W: f64 = 28.0;
    /// Space to the right of the viewport for the + button (and a little air).
    const RESERVE: f64 = PLUS_W + 8.0;
    pub const TAB_Y: f64 = 2.0;
    pub const TAB_H: f64 = 26.0;
    pub const CLOSE_W: f64 = 16.0;
    /// A tab's close button starts this far from the tab's right edge and this far below its top.
    pub const CLOSE_INSET: f64 = 22.0;
    pub const CLOSE_TOP: f64 = 5.0;
    /// Points scrolled per notch of a (non-precise) mouse wheel.
    const WHEEL_STEP: f64 = 40.0;
    /// A dragged tab held this close (points) to a clipped edge of the row scrolls it...
    const EDGE_ZONE: f64 = 24.0;
    /// ...at up to this many points per second, reached with the pointer on the edge itself.
    const EDGE_SPEED: f64 = 600.0;

    /// `n` equally wide tabs in a strip `strip_w` wide. The `off` arguments below are the scroll
    /// offset: the content x shown at the viewport's left edge.
    #[derive(Clone, Copy)]
    pub struct Row {
        pub n: usize,
        pub tab_w: f64,
        /// Width on screen for tabs; the + button sits to the right of it.
        pub viewport: f64,
    }

    impl Row {
        pub fn new(strip_w: f64, n: usize) -> Row {
            let viewport = (strip_w - RESERVE).max(0.0);
            let tab_w = if n == 0 { TAB_MAX } else { (viewport / n as f64).clamp(TAB_MIN, TAB_MAX).floor() };
            Row { n, tab_w, viewport }
        }

        pub fn content(&self) -> f64 {
            self.n as f64 * self.tab_w
        }

        pub fn overflows(&self) -> bool {
            self.content() > self.viewport
        }

        pub fn max_offset(&self) -> f64 {
            (self.content() - self.viewport).max(0.0)
        }

        pub fn clamp(&self, off: f64) -> f64 {
            if off.is_nan() { 0.0 } else { off.clamp(0.0, self.max_offset()) }
        }

        /// Smallest scroll that makes tab `i` fully visible (`off` itself if it already is).
        pub fn reveal(&self, off: f64, i: usize) -> f64 {
            if self.n == 0 {
                return 0.0;
            }
            let left = i.min(self.n - 1) as f64 * self.tab_w;
            let right = left + self.tab_w;
            let off = self.clamp(off);
            if self.tab_w >= self.viewport {
                return self.clamp(left); // tab wider than the viewport: show its favicon end
            }
            let new = if left < off {
                left
            } else if right > off + self.viewport {
                right - self.viewport
            } else {
                off
            };
            self.clamp(new)
        }

        /// Left edge of tab `i` on screen.
        pub fn tab_x(&self, i: usize, off: f64) -> f64 {
            i as f64 * self.tab_w - off
        }

        /// Left edge of the + button: right after the last tab, pinned at the viewport edge once
        /// the row scrolls.
        pub fn plus_x(&self) -> f64 {
            self.content().min(self.viewport) + 2.0
        }

        /// Tab under strip x `x`. Everything right of the viewport belongs to the + button.
        pub fn tab_at(&self, x: f64, off: f64) -> Option<usize> {
            if self.n == 0 || x < 0.0 || x >= self.viewport {
                return None;
            }
            let i = ((x + off) / self.tab_w).floor();
            if i < 0.0 {
                return None;
            }
            let i = i as usize;
            (i < self.n).then_some(i)
        }

        /// Is strip x `x` over tab `i`'s close button (horizontally)? A button scrolled partly out
        /// of the viewport can't be clicked.
        pub fn on_close(&self, i: usize, x: f64, off: f64) -> bool {
            let left = self.tab_x(i, off) + self.tab_w - CLOSE_INSET;
            x >= left && x < left + CLOSE_W && x >= 0.0 && x < self.viewport
        }

        /// Content x of the left edge of a tab being dragged: the pointer at strip x `px` (held at the
        /// edge of the viewport once it leaves it), holding the tab `grab` px from its left edge,
        /// kept inside the row.
        pub fn drag_x(&self, px: f64, off: f64, grab: f64) -> f64 {
            (px.clamp(0.0, self.viewport) + off - grab).clamp(0.0, (self.n.max(1) - 1) as f64 * self.tab_w)
        }

        /// Slot a dragged tab whose left edge is at content x `dx` would drop into.
        pub fn drop_slot(&self, dx: f64) -> usize {
            (((dx + self.tab_w / 2.0) / self.tab_w).floor().max(0.0) as usize).min(self.n.saturating_sub(1))
        }
    }

    /// Scroll-offset change for one wheel or trackpad event (`scrollingDeltaX/Y`). Trackpads send
    /// both axes: the dominant one wins. A plain wheel only has deltaY, which scrolls the row
    /// sideways too. Non-precise deltas count lines, so they are scaled to points. A positive delta
    /// means "content moves right/down", which shrinks the offset.
    pub fn scroll_delta(dx: f64, dy: f64, precise: bool) -> f64 {
        let d = if dx.abs() > dy.abs() { dx } else { dy };
        -(if precise { d } else { d * WHEEL_STEP })
    }

    /// Scroll velocity in points per second (negative: back towards the first tab) for a tab dragged
    /// with the pointer at strip x `px`. Zero outside the two edge zones, proportional to how deep
    /// the pointer is inside one, and no faster than at the edge for a pointer past it.
    pub fn edge_speed(px: f64, viewport: f64) -> f64 {
        let left = ((EDGE_ZONE - px) / EDGE_ZONE).clamp(0.0, 1.0);
        let right = ((px - (viewport - EDGE_ZONE)) / EDGE_ZONE).clamp(0.0, 1.0);
        (right - left) * EDGE_SPEED
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        // strip 684 wide => viewport 648
        const W: f64 = 684.0;

        #[test]
        fn width_shrinks_then_stops_at_min() {
            assert_eq!(Row::new(W, 0).tab_w, TAB_MAX);
            assert_eq!(Row::new(W, 1).tab_w, TAB_MAX);
            assert_eq!(Row::new(W, 3).tab_w, 168.0); // 648/3 = 216 -> capped
            assert_eq!(Row::new(W, 4).tab_w, 162.0);
            assert_eq!(Row::new(W, 8).tab_w, 81.0);
            assert!(!Row::new(W, 8).overflows());
            assert_eq!(Row::new(W, 9).tab_w, TAB_MIN); // 72 -> clamped to 80
            assert!(Row::new(W, 9).overflows());
            assert_eq!(Row::new(W, 100).tab_w, TAB_MIN);
        }

        #[test]
        fn max_offset_and_clamp() {
            let r = Row::new(W, 20); // content 1600, viewport 648
            assert_eq!(r.content(), 1600.0);
            assert_eq!(r.max_offset(), 952.0);
            assert_eq!(r.clamp(-10.0), 0.0);
            assert_eq!(r.clamp(500.0), 500.0);
            assert_eq!(r.clamp(5000.0), 952.0);
            assert_eq!(r.clamp(f64::NAN), 0.0);
            let fits = Row::new(W, 5);
            assert_eq!(fits.max_offset(), 0.0);
            assert_eq!(fits.clamp(300.0), 0.0);
        }

        #[test]
        fn closing_tabs_leaves_no_gap() {
            // scrolled to the far end of 20 tabs, then 15 are closed
            let before = Row::new(W, 20);
            let off = before.max_offset();
            let after = Row::new(W, 12); // content 960 -> max 312
            assert_eq!(after.clamp(off), 312.0);
            let few = Row::new(W, 5);
            assert_eq!(few.clamp(off), 0.0);
            // the last tab's right edge never ends up left of the viewport's right edge
            let o = after.clamp(off);
            assert!(after.tab_x(after.n - 1, o) + after.tab_w >= after.viewport - 0.001);
        }

        #[test]
        fn narrowing_the_strip_keeps_offset_valid() {
            let wide = Row::new(1200.0, 20);
            let off = wide.max_offset();
            let narrow = Row::new(500.0, 20);
            assert!(narrow.clamp(off) <= narrow.max_offset());
            let wider = Row::new(2400.0, 20); // everything fits
            assert_eq!(wider.clamp(off), 0.0);
        }

        #[test]
        fn reveal_moves_minimally() {
            let r = Row::new(W, 20); // viewport 648, tab 80
            assert_eq!(r.reveal(0.0, 0), 0.0);
            assert_eq!(r.reveal(0.0, 7), 0.0); // tab 7 spans 560..640, inside
            assert_eq!(r.reveal(0.0, 8), 640.0 + 80.0 - 648.0); // right edge flush with viewport
            assert_eq!(r.reveal(500.0, 2), 160.0); // off to the left -> left edge flush
            assert_eq!(r.reveal(300.0, 6), 300.0); // 480..560 inside 300..948 -> unchanged
            assert_eq!(r.reveal(0.0, 19), r.max_offset());
            assert_eq!(r.reveal(r.max_offset(), 0), 0.0);
            assert_eq!(r.reveal(0.0, 99), r.max_offset()); // out-of-range index is clamped
            // result always shows the whole tab
            for i in 0..20 {
                for start in [0.0, 100.0, 333.0, 952.0] {
                    let o = r.reveal(start, i);
                    let x = r.tab_x(i, o);
                    assert!(x >= -1e-9 && x + r.tab_w <= r.viewport + 1e-9, "tab {i} start {start} -> off {o}");
                }
            }
        }

        #[test]
        fn reveal_when_everything_fits_or_empty() {
            assert_eq!(Row::new(W, 4).reveal(123.0, 3), 0.0);
            assert_eq!(Row::new(W, 0).reveal(123.0, 0), 0.0);
        }

        #[test]
        fn reveal_tab_wider_than_viewport_shows_left_end() {
            let r = Row::new(RESERVE + 40.0, 3); // viewport 40 < tab 80
            assert_eq!(r.viewport, 40.0);
            assert_eq!(r.reveal(0.0, 2), r.clamp(160.0));
        }

        #[test]
        fn plus_follows_tabs_then_pins() {
            let few = Row::new(W, 3);
            assert_eq!(few.plus_x(), 3.0 * 168.0 + 2.0);
            let full = Row::new(W, 8);
            assert_eq!(full.plus_x(), 8.0 * 81.0 + 2.0);
            let many = Row::new(W, 30);
            assert_eq!(many.plus_x(), 648.0 + 2.0);
            // the + button always fits inside the strip
            for n in 0..60 {
                let r = Row::new(W, n);
                assert!(r.plus_x() + PLUS_W <= W, "n={n}");
            }
        }

        #[test]
        fn hit_uses_scroll_offset() {
            let r = Row::new(W, 20);
            assert_eq!(r.tab_at(0.0, 0.0), Some(0));
            assert_eq!(r.tab_at(79.9, 0.0), Some(0));
            assert_eq!(r.tab_at(80.0, 0.0), Some(1));
            assert_eq!(r.tab_at(0.0, 100.0), Some(1)); // content x 100 -> tab 1
            assert_eq!(r.tab_at(60.0, 100.0), Some(2)); // content x 160 -> tab 2
            assert_eq!(r.tab_at(647.0, 952.0), Some(19)); // last tab at far end
            assert_eq!(r.tab_at(-1.0, 0.0), None);
            assert_eq!(r.tab_at(648.0, 0.0), None); // gap/+ area is not a tab
            assert_eq!(r.tab_at(700.0, 0.0), None);
            assert_eq!(Row::new(W, 0).tab_at(10.0, 0.0), None);
            // non-overflow: space after the last tab is empty
            let few = Row::new(W, 3);
            assert_eq!(few.tab_at(3.0 * 168.0 - 1.0, 0.0), Some(2));
            assert_eq!(few.tab_at(3.0 * 168.0 + 1.0, 0.0), None);
        }

        #[test]
        fn close_button_hit_follows_scroll() {
            let r = Row::new(W, 20);
            // tab 0, no scroll: close spans [80-22, 80-22+16) = [58, 74)
            assert!(r.on_close(0, 58.0, 0.0));
            assert!(r.on_close(0, 73.9, 0.0));
            assert!(!r.on_close(0, 57.9, 0.0));
            assert!(!r.on_close(0, 74.0, 0.0));
            // scrolled by 100: tab 1 starts at -20, its X at [38, 54)
            assert!(r.on_close(1, 40.0, 100.0));
            assert!(!r.on_close(1, 60.0, 100.0));
            // far end: tab 19 is at viewport x 568..648, its X at [626, 642)
            assert!(r.on_close(19, 626.0, 952.0));
            assert!(r.on_close(19, 641.9, 952.0));
            assert!(!r.on_close(19, 642.0, 952.0));
            // an X that is scrolled out of (or clipped by) the viewport is not clickable
            assert!(!r.on_close(8, 698.0, 0.0)); // tab 8 starts at 640, X at 698.. is past the 648 viewport
            assert!(!r.on_close(0, 60.0, 100.0)); // tab 0 is scrolled off the left edge
            // at min width the X always has room beside the favicon (10 px pad + 16 px icon + gap)
            const { assert!(TAB_MIN - CLOSE_INSET >= 10.0 + 16.0 + 6.0) };
        }

        #[test]
        fn drag_math_accounts_for_offset() {
            let r = Row::new(W, 20);
            // grab tab 5 (content 400..480) 30 px in, pointer at strip x 40 with offset 400 -> pointer content x 440 -> tab 5
            assert_eq!(r.tab_at(40.0, 400.0), Some(5));
            let dx = r.drag_x(40.0, 400.0, 30.0);
            assert_eq!(dx, 410.0);
            assert_eq!(r.drop_slot(dx), 5);
            // drag right by 100: pointer x 140 -> content 540 -> left edge 510 -> slot (510+40)/80 = 6
            assert_eq!(r.drop_slot(r.drag_x(140.0, 400.0, 30.0)), 6);
            // clamped at both ends of the row
            assert_eq!(r.drag_x(-500.0, 0.0, 30.0), 0.0);
            assert_eq!(r.drag_x(5000.0, 952.0, 30.0), 19.0 * 80.0);
            assert_eq!(r.drop_slot(0.0), 0);
            assert_eq!(r.drop_slot(19.0 * 80.0), 19);
            assert_eq!(r.drop_slot(1e9), 19);
            // a pointer outside the strip counts as being at its edge: the dragged tab doesn't run away
            assert_eq!(r.drag_x(700.0, 400.0, 30.0), 400.0 + 648.0 - 30.0);
            assert_eq!(r.drag_x(-100.0, 400.0, 30.0), 400.0 - 30.0);
            // pressing a half-hidden tab at the edge and nudging the mouse must not reorder it
            let grab = 644.0 - r.tab_x(8, 0.0); // tab 8 spans 640..720, the viewport ends at 648
            assert_eq!(r.tab_at(644.0, 0.0), Some(8));
            assert_eq!(r.drop_slot(r.drag_x(646.0, 0.0, grab)), 8);
            assert_eq!(r.drop_slot(r.drag_x(700.0, 0.0, grab)), 8);
            // a tab wider than the viewport, or a row of one, can't make the clamps panic
            assert!((0.0..=160.0).contains(&Row::new(RESERVE + 40.0, 3).drag_x(100.0, 0.0, 10.0)));
            assert_eq!(Row::new(W, 1).drag_x(300.0, 0.0, 10.0), 0.0);
        }

        #[test]
        fn scroll_delta_mapping() {
            // trackpad swiping content left (dx < 0) advances to later tabs
            assert_eq!(scroll_delta(-30.0, 0.0, true), 30.0);
            assert_eq!(scroll_delta(30.0, 2.0, true), -30.0);
            // dominant axis wins on a diagonal swipe
            assert_eq!(scroll_delta(5.0, -40.0, true), 40.0);
            // plain wheel: dy only, in lines
            assert_eq!(scroll_delta(0.0, -1.0, false), WHEEL_STEP);
            assert_eq!(scroll_delta(0.0, 2.0, false), -2.0 * WHEEL_STEP);
            assert_eq!(scroll_delta(0.0, 0.0, true), 0.0);
            // applying it stays inside the range
            let r = Row::new(W, 20);
            let mut off = 0.0;
            for _ in 0..100 {
                off = r.clamp(off + scroll_delta(0.0, -1.0, false));
            }
            assert_eq!(off, r.max_offset());
            for _ in 0..100 {
                off = r.clamp(off + scroll_delta(0.0, 1.0, false));
            }
            assert_eq!(off, 0.0);
        }

        #[test]
        fn edge_scroll_speed_follows_depth() {
            let v = 648.0;
            // still in the middle, and exactly on the border of either zone
            assert_eq!(edge_speed(300.0, v), 0.0);
            assert_eq!(edge_speed(EDGE_ZONE, v), 0.0);
            assert_eq!(edge_speed(v - EDGE_ZONE, v), 0.0);
            // proportional to depth: the left edge scrolls back, the right edge scrolls on
            assert_eq!(edge_speed(EDGE_ZONE / 2.0, v), -EDGE_SPEED / 2.0);
            assert_eq!(edge_speed(0.0, v), -EDGE_SPEED);
            assert_eq!(edge_speed(v - EDGE_ZONE / 2.0, v), EDGE_SPEED / 2.0);
            assert_eq!(edge_speed(v, v), EDGE_SPEED);
            // a pointer outside the strip is as deep as it gets, never faster
            assert_eq!(edge_speed(-500.0, v), -EDGE_SPEED);
            assert_eq!(edge_speed(9000.0, v), EDGE_SPEED);
            // it only grows towards the edge
            let mut last = 0.0;
            for k in 0..=EDGE_ZONE as usize {
                let s = edge_speed(v - EDGE_ZONE + k as f64, v);
                assert!(s >= last);
                last = s;
            }
            // strips narrower than the two zones stay finite
            for w in [0.0, 10.0, 36.0] {
                for px in [-5.0, 0.0, 5.0, 20.0, 50.0] {
                    assert!(edge_speed(px, w).is_finite());
                }
            }
        }

        #[test]
        fn drop_slot_follows_a_row_scrolling_under_the_pointer() {
            let r = Row::new(W, 20);
            // pointer parked in the right zone, holding the tab 30 px in: the slot advances at most one
            // per step of the scroll and ends on the last tab
            let (mut off, mut slot) = (0.0, r.drop_slot(r.drag_x(r.viewport, 0.0, 30.0)));
            while off < r.max_offset() {
                off = r.clamp(off + 10.0);
                let s = r.drop_slot(r.drag_x(r.viewport, off, 30.0));
                assert!(s == slot || s == slot + 1);
                slot = s;
            }
            assert_eq!(slot, 19);
            // and back down to the first tab with the pointer in the left zone
            slot = r.drop_slot(r.drag_x(0.0, off, 30.0));
            while off > 0.0 {
                off = r.clamp(off - 10.0);
                let s = r.drop_slot(r.drag_x(0.0, off, 30.0));
                assert!(s == slot || s + 1 == slot);
                slot = s;
            }
            assert_eq!(slot, 0);
        }

        #[test]
        fn tiny_strip_does_not_panic_or_nan() {
            for w in [0.0, 10.0, 36.0, 60.0] {
                for n in [0usize, 1, 5] {
                    let r = Row::new(w, n);
                    assert!(r.tab_w.is_finite() && r.viewport >= 0.0);
                    let o = r.reveal(0.0, 0);
                    assert!(o.is_finite() && o >= 0.0);
                    let _ = r.tab_at(0.0, o);
                    assert!(r.plus_x().is_finite());
                }
            }
        }
    }
}

#[derive(Default)]
pub struct StripIvars {
    pub owner: RefCell<Weak<HushWindow>>,
    hover: Cell<Option<usize>>,
    hover_close: Cell<bool>,
    hover_plus: Cell<bool>,
    press_close: Cell<Option<usize>>,
    drag: Cell<Option<(usize, f64)>>, // (tab index, grab offset inside the tab)
    drag_x: Cell<f64>,                // dragged tab's left edge, in content coordinates
    drag_px: Cell<f64>,               // pointer x (strip coordinates) at the last press or drag event
    drag_from: Cell<Option<f64>>,     // pointer x at the press, until it has moved past the click slop
    autoscroll: RefCell<Option<Retained<NSTimer>>>, // steps the row while a dragged tab is held at an edge
    tick: Cell<Option<Instant>>,      // time of the last auto-scroll step
    scroll: Cell<f64>,                // horizontal scroll offset of the tab row
    reveal: Cell<bool>,               // scroll the active tab into view at the next layout
    last_w: Cell<f64>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "HushTabStrip"]
    #[ivars = StripIvars]
    pub struct TabStrip;

    impl TabStrip {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool { true }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _e: Option<&NSEvent>) -> bool { true }

        #[unsafe(method(mouseDownCanMoveWindow))]
        fn can_move(&self) -> bool { false }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, dirty: NSRect) { self.draw(dirty); }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, e: &NSEvent) { self.update_hover(self.point(e)); }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, e: &NSEvent) { self.update_hover(self.point(e)); }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _e: &NSEvent) {
            self.ivars().hover.set(None);
            self.ivars().hover_close.set(false);
            self.ivars().hover_plus.set(false);
            self.setNeedsDisplay(true);
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, e: &NSEvent) { self.on_mouse_down(e); }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, e: &NSEvent) { self.on_drag(e); }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, e: &NSEvent) { self.on_mouse_up(e); }

        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, e: &NSEvent) {
            if let (Some(i), _) = self.hit(self.point(e)) {
                if let Some(w) = self.owner() { w.close_tab(i); }
            }
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, e: &NSEvent) {
            if !self.on_scroll(e) {
                let _: () = unsafe { msg_send![super(self), scrollWheel: e] };
            }
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, e: &NSEvent) { self.context_menu(e); }

        #[unsafe(method(ctxAction:))]
        fn ctx_action(&self, sender: &NSMenuItem) {
            let tag = sender.tag();
            let (idx, op) = ((tag >> 8) as usize, tag & 0xff);
            if let Some(w) = self.owner() { w.tab_context_action(idx, op); }
        }
    }
);

impl TabStrip {
    pub fn new(mtm: MainThreadMarker, owner: &HushWindow) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(StripIvars::default());
        let v: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
        *v.ivars().owner.borrow_mut() = Weak::from(owner);
        // Views stopped clipping to their bounds by default in macOS 14: the row must not paint
        // over the buttons next to it. (`draw` also clips, which covers older systems.)
        if v.respondsToSelector(sel!(setClipsToBounds:)) {
            v.setClipsToBounds(true);
        }
        let opts = NSTrackingAreaOptions::MouseEnteredAndExited
            | NSTrackingAreaOptions::MouseMoved
            | NSTrackingAreaOptions::ActiveAlways
            | NSTrackingAreaOptions::InVisibleRect;
        let area = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(NSTrackingArea::alloc(), NSRect::ZERO, opts, Some(&v), None)
        };
        v.addTrackingArea(&area);
        v
    }

    fn owner(&self) -> Option<Retained<HushWindow>> {
        self.ivars().owner.borrow().load()
    }

    fn point(&self, e: &NSEvent) -> NSPoint {
        self.convertPoint_fromView(e.locationInWindow(), None)
    }

    fn count(&self) -> usize {
        self.owner().map(|w| w.tab_count()).unwrap_or(0)
    }

    /// Row geometry and scroll offset right now. Applies a pending "reveal the active tab"
    /// request and keeps the offset valid (tabs closed, strip resized), so every caller agrees.
    fn geometry(&self) -> (geom::Row, f64) {
        let iv = self.ivars();
        let w = self.bounds().size.width;
        let row = geom::Row::new(w, self.count());
        if (w - iv.last_w.get()).abs() > 0.5 {
            iv.last_w.set(w);
            iv.reveal.set(true);
        }
        let mut off = row.clamp(iv.scroll.get());
        // Not while a tab is being dragged: the row has to hold still under the pointer.
        if iv.drag.get().is_none() && iv.reveal.replace(false) {
            if let Some(o) = self.owner() { off = row.reveal(off, o.active_index()); }
        }
        iv.scroll.set(off);
        (row, off)
    }

    /// Scroll so the active tab is fully visible (tab switched, opened or closed).
    pub fn reveal_active(&self) {
        self.ivars().reveal.set(true);
        self.setNeedsDisplay(true);
    }

    /// Repaint just tab `i` (progress ticks), if it is on screen.
    pub fn invalidate_tab(&self, i: usize) {
        let (row, off) = self.geometry();
        let x = row.tab_x(i, off);
        if i < row.n && x + row.tab_w > 0.0 && x < row.viewport {
            self.setNeedsDisplayInRect(rect(x, 0.0, row.tab_w, self.bounds().size.height));
        }
    }

    fn plus_rect(&self) -> NSRect {
        let (row, _) = self.geometry();
        rect(row.plus_x(), geom::TAB_Y, geom::PLUS_W, geom::TAB_H)
    }

    fn close_rect(r: NSRect) -> NSRect {
        rect(r.origin.x + r.size.width - geom::CLOSE_INSET, r.origin.y + geom::CLOSE_TOP, geom::CLOSE_W, geom::CLOSE_W)
    }

    /// (tab index, on close button) for a point in strip coordinates.
    fn hit(&self, p: NSPoint) -> (Option<usize>, bool) {
        let (row, off) = self.geometry();
        if p.y < geom::TAB_Y || p.y >= geom::TAB_Y + geom::TAB_H {
            return (None, false);
        }
        match row.tab_at(p.x, off) {
            // The tab under the pointer is hovered, so its close button is showing.
            Some(i) => {
                let top = geom::TAB_Y + geom::CLOSE_TOP;
                (Some(i), row.on_close(i, p.x, off) && p.y >= top && p.y < top + geom::CLOSE_W)
            }
            None => (None, false),
        }
    }

    fn update_hover(&self, p: NSPoint) {
        let (i, close) = self.hit(p);
        let plus = ui::contains(self.plus_rect(), p);
        let iv = self.ivars();
        if iv.hover.get() != i || iv.hover_close.get() != close || iv.hover_plus.get() != plus {
            iv.hover.set(i);
            iv.hover_close.set(close);
            iv.hover_plus.set(plus);
            self.setNeedsDisplay(true);
        }
    }

    fn on_mouse_down(&self, e: &NSEvent) {
        let p = self.point(e);
        let Some(w) = self.owner() else { return };
        if ui::contains(self.plus_rect(), p) {
            w.new_tab_action();
            return;
        }
        match self.hit(p) {
            (Some(i), true) => self.ivars().press_close.set(Some(i)),
            (Some(i), false) => {
                if e.modifierFlags().contains(NSEventModifierFlags::Command) {
                    return;
                }
                let (row, off) = self.geometry();
                w.activate(i);
                self.ivars().drag.set(Some((i, p.x + off - row.tab_x(i, 0.0))));
                self.ivars().drag_x.set(row.tab_x(i, 0.0));
                self.ivars().drag_px.set(p.x);
                self.ivars().drag_from.set(Some(p.x));
            }
            (None, _) => {
                if e.clickCount() == 2 {
                    if let Some(win) = self.window() { win.performZoom(None); }
                } else if let Some(win) = self.window() {
                    win.performWindowDragWithEvent(e);
                }
            }
        }
    }

    /// Hold the dragged tab at the pointer (strip x `px`) and move it when it reaches another slot.
    fn drag_to(&self, px: f64) {
        let Some((i, grab)) = self.ivars().drag.get() else { return };
        let Some(w) = self.owner() else { return };
        let (row, off) = self.geometry();
        if row.n < 2 {
            return;
        }
        let dx = row.drag_x(px, off, grab);
        self.ivars().drag_x.set(dx);
        let target = row.drop_slot(dx);
        if target != i {
            w.move_tab(i, target);
            self.ivars().drag.set(Some((target, grab)));
        }
        self.setNeedsDisplay(true);
    }

    fn on_drag(&self, e: &NSEvent) {
        let iv = self.ivars();
        if iv.drag.get().is_none() {
            return;
        }
        let px = self.point(e).x;
        iv.drag_px.set(px);
        self.drag_to(px);
        // The wobble of a click must not start scrolling the row.
        if let Some(x0) = iv.drag_from.get() {
            if (px - x0).abs() < DRAG_SLOP {
                return;
            }
            iv.drag_from.set(None);
        }
        self.update_autoscroll();
    }

    /// While a tab is dragged, run the scroll timer if the pointer is in an edge zone the row can
    /// still scroll towards, and stop it otherwise. The timer is what keeps the row moving while the
    /// pointer is held still: no drag events arrive then.
    fn update_autoscroll(&self) {
        let iv = self.ivars();
        let (row, off) = self.geometry();
        let v = geom::edge_speed(iv.drag_px.get(), row.viewport);
        if !((v < 0.0 && off > 0.0) || (v > 0.0 && off < row.max_offset())) {
            self.stop_autoscroll();
        } else if iv.autoscroll.borrow().is_none() {
            iv.tick.set(Some(Instant::now()));
            let weak = Weak::from(self);
            let block = RcBlock::new(move |t: NonNull<NSTimer>| match weak.load() {
                Some(strip) => strip.autoscroll_tick(),
                None => unsafe { t.as_ref() }.invalidate(),
            });
            *iv.autoscroll.borrow_mut() =
                Some(unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(AUTOSCROLL_DT, true, &block) });
        }
    }

    fn autoscroll_tick(&self) {
        let iv = self.ivars();
        // No drag (or no button down: the mouse-up got lost) means nothing left to scroll for.
        if iv.drag.get().is_none() || NSEvent::pressedMouseButtons() & 1 == 0 {
            self.stop_autoscroll();
            return;
        }
        let (row, off) = self.geometry();
        let now = Instant::now();
        let dt = iv.tick.replace(Some(now)).map_or(0.0, |t| now.duration_since(t).as_secs_f64()).min(0.1);
        let to = row.clamp(off + geom::edge_speed(iv.drag_px.get(), row.viewport) * dt);
        if to == off {
            self.stop_autoscroll();
            return;
        }
        iv.scroll.set(to);
        self.drag_to(iv.drag_px.get());
    }

    fn stop_autoscroll(&self) {
        if let Some(t) = self.ivars().autoscroll.borrow_mut().take() {
            t.invalidate();
        }
    }

    fn on_mouse_up(&self, e: &NSEvent) {
        let p = self.point(e);
        self.stop_autoscroll();
        if let Some(i) = self.ivars().press_close.take() {
            if let (Some(j), true) = self.hit(p) {
                if i == j {
                    if let Some(w) = self.owner() { w.close_tab(i); }
                }
            }
        }
        // A tab dropped past the edge (or pressed half hidden) is brought into view on release.
        if self.ivars().drag.take().is_some() {
            self.ivars().reveal.set(true);
        }
        self.update_hover(p);
        self.setNeedsDisplay(true);
    }

    /// Scroll the row with the wheel or trackpad. False when it all fits and there is nothing to scroll.
    fn on_scroll(&self, e: &NSEvent) -> bool {
        let (row, off) = self.geometry();
        if !row.overflows() {
            return false;
        }
        let to = row.clamp(off + geom::scroll_delta(e.scrollingDeltaX(), e.scrollingDeltaY(), e.hasPreciseScrollingDeltas()));
        if to != off {
            self.ivars().scroll.set(to);
            // A dragged tab stays under the pointer while the row moves beneath it.
            if self.ivars().drag.get().is_some() {
                self.drag_to(self.ivars().drag_px.get());
            }
            self.setNeedsDisplay(true);
            // The tabs moved under a still pointer.
            self.update_hover(self.point(e));
        }
        true
    }

    fn context_menu(&self, e: &NSEvent) {
        let (Some(i), _) = self.hit(self.point(e)) else { return };
        let mtm = self.mtm();
        let menu = NSMenu::new(mtm);
        let items: [(&str, isize); 6] = [
            ("New Tab to the Right", 1),
            ("Reload", 2),
            ("Duplicate", 3),
            ("", 0),
            ("Close Tab", 4),
            ("Close Other Tabs", 5),
        ];
        for (title, op) in items {
            if title.is_empty() {
                menu.addItem(&NSMenuItem::separatorItem(mtm));
                continue;
            }
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm), &NSString::from_str(title), Some(sel!(ctxAction:)), &NSString::new())
            };
            unsafe { item.setTarget(Some(self)) };
            item.setTag(((i as isize) << 8) | op);
            menu.addItem(&item);
        }
        NSMenu::popUpContextMenu_withEvent_forView(&menu, e, self);
    }

    fn draw(&self, dirty: NSRect) {
        let Some(w) = self.owner() else { return };
        let (row, off) = self.geometry();
        let tabs = w.tab_snapshot();
        let active = w.active_index();
        let iv = self.ivars();
        let dragging = iv.drag.get().map(|d| d.0).filter(|&d| d < tabs.len());
        let font = ui::font(13.0);
        let height = self.bounds().size.height;
        let viewport = rect(0.0, 0.0, row.viewport, height);
        let order: Vec<usize> = (0..tabs.len()).filter(|&i| Some(i) != dragging).chain(dragging).collect();
        // Tabs scrolled out of view must not paint over the + button or the buttons beside the strip.
        NSGraphicsContext::saveGraphicsState_class();
        NSBezierPath::clipRect(viewport);
        for i in order {
            let t = &tabs[i];
            let x = if dragging == Some(i) { iv.drag_x.get() - off } else { row.tab_x(i, off) };
            let r = rect(x, geom::TAB_Y, row.tab_w, geom::TAB_H);
            if !intersects(r, dirty) || !intersects(r, viewport) {
                continue;
            }
            let is_active = i == active;
            let hovered = iv.hover.get() == Some(i);
            let bg = if dragging == Some(i) {
                Some(0x161616)
            } else if hovered && !is_active {
                Some(0x111111)
            } else {
                None
            };
            if let Some(bgc) = bg {
                ui::fill_round(rect(r.origin.x + 2.0, r.origin.y, r.size.width - 4.0, r.size.height), 7.0, &rgb(bgc));
            }
            let icon_r = rect(r.origin.x + 10.0, r.origin.y + 5.0, 16.0, 16.0);
            if let Some(img) = &t.favicon {
                ui::draw_image(img, icon_r);
            } else {
                let (name, col) = if t.newtab { ("asterisk", c::TEXT) } else { ("globe", c::TEXT_DIM) };
                if let Some(img) = ui::symbol(name, 12.0, col) {
                    let s = img.size();
                    ui::draw_image(&img, ui::centered(s, icon_r));
                }
            }
            let show_close = is_active || hovered;
            let tx = r.origin.x + 32.0;
            let tw = r.size.width - 32.0 - if show_close { 26.0 } else { 8.0 };
            if tw > 4.0 {
                let color = if is_active { rgb(c::TEXT) } else { rgb(c::TEXT_DIM) };
                let title_r = rect(tx, r.origin.y, tw, r.size.height);
                ui::draw_text(&t.title, title_r, &font, &color, false);
                if ui::text_width(&t.title, &font) > tw {
                    let fade = 22.0f64.min(tw);
                    let base = bg.unwrap_or(c::BG);
                    if let Some(g) = NSGradient::initWithStartingColor_endingColor(NSGradient::alloc(), &rgba(base, 0.0), &rgb(base)) {
                        g.drawInRect_angle(rect(tx + tw - fade, r.origin.y + 1.0, fade + 0.5, r.size.height - 2.0), 0.0);
                    }
                }
            }
            if show_close {
                let cr = Self::close_rect(r);
                if hovered && iv.hover_close.get() {
                    ui::fill_round(cr, 8.0, &rgb(0x2a2a2a));
                }
                let col = if is_active { c::TEXT } else { c::TEXT_DIM };
                if let Some(img) = ui::symbol("xmark", 9.5, col) {
                    ui::draw_image(&img, ui::centered(img.size(), cr));
                }
            }
            if t.loading {
                // thin activity line under the favicon
                let lr = rect(icon_r.origin.x, icon_r.origin.y + 18.0, 16.0 * t.progress.max(0.15), 1.5);
                ui::fill_round(lr, 0.75, &rgb(c::ACCENT));
            }
        }
        // Soft edges where tabs continue past the viewport.
        if off > 0.5 {
            fade_edge(rect(0.0, 0.0, EDGE_FADE, height), true);
        }
        if off < row.max_offset() - 0.5 {
            fade_edge(rect(row.viewport - EDGE_FADE, 0.0, EDGE_FADE, height), false);
        }
        NSGraphicsContext::restoreGraphicsState_class();
        let pr = rect(row.plus_x(), geom::TAB_Y, geom::PLUS_W, geom::TAB_H);
        if iv.hover_plus.get() {
            ui::fill_round(ui::centered(NSSize::new(26.0, 26.0), pr), 7.0, &rgb(0x161616));
        }
        if let Some(img) = ui::symbol("plus", 12.5, c::ICON) {
            ui::draw_image(&img, ui::centered(img.size(), pr));
        }
    }
}

fn intersects(a: NSRect, b: NSRect) -> bool {
    a.origin.x < b.origin.x + b.size.width
        && b.origin.x < a.origin.x + a.size.width
        && a.origin.y < b.origin.y + b.size.height
        && b.origin.y < a.origin.y + a.size.height
}

/// Background-colored gradient over `r`: opaque at the strip edge, clear towards the tabs.
fn fade_edge(r: NSRect, left: bool) {
    let (from, to) = if left { (1.0, 0.0) } else { (0.0, 1.0) };
    if let Some(g) = NSGradient::initWithStartingColor_endingColor(NSGradient::alloc(), &rgba(c::BG, from), &rgba(c::BG, to)) {
        g.drawInRect_angle(r, 0.0);
    }
}

/// Plain data copied out of the tab objects for drawing.
pub struct TabDraw {
    pub title: String,
    pub favicon: Option<Retained<objc2_app_kit::NSImage>>,
    pub newtab: bool,
    pub loading: bool,
    pub progress: f64,
}

#[allow(dead_code)]
fn _unused(_: Option<&AnyObject>, _: Sel) {}
