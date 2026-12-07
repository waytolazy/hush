//! The horizontal tab strip that shares the top row with the address bar.

use std::cell::{Cell, RefCell};

use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, Sel};
use objc2::{AnyThread, define_class, msg_send, sel, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSEvent, NSEventModifierFlags, NSGradient, NSMenu, NSMenuItem, NSTrackingArea,
    NSTrackingAreaOptions, NSView,
};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString};

use crate::ui::{self, c, rect, rgb, rgba};
use crate::window::HushWindow;

pub const TAB_MAX: f64 = 168.0;
const TAB_MIN: f64 = 36.0;
const PLUS_W: f64 = 28.0;

#[derive(Default)]
pub struct StripIvars {
    pub owner: RefCell<Weak<HushWindow>>,
    hover: Cell<Option<usize>>,
    hover_close: Cell<bool>,
    hover_plus: Cell<bool>,
    press_close: Cell<Option<usize>>,
    drag: Cell<Option<(usize, f64)>>, // (tab index, grab offset)
    drag_x: Cell<f64>,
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
        fn draw_rect(&self, _dirty: NSRect) { self.draw(); }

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

    fn tab_width(&self, n: usize) -> f64 {
        let avail = self.bounds().size.width - PLUS_W - 8.0;
        if n == 0 {
            return TAB_MAX;
        }
        (avail / n as f64).clamp(TAB_MIN, TAB_MAX).floor()
    }

    fn tab_rect(&self, i: usize, n: usize) -> NSRect {
        let tw = self.tab_width(n);
        rect(i as f64 * tw, 2.0, tw, 26.0)
    }

    fn plus_rect(&self, n: usize) -> NSRect {
        let tw = self.tab_width(n);
        rect(n as f64 * tw + 2.0, 2.0, PLUS_W, 26.0)
    }

    fn close_rect(r: NSRect) -> NSRect {
        rect(r.origin.x + r.size.width - 22.0, r.origin.y + 5.0, 16.0, 16.0)
    }

    fn count(&self) -> usize {
        self.owner().map(|w| w.tab_count()).unwrap_or(0)
    }

    /// (tab index, on close button)
    fn hit(&self, p: NSPoint) -> (Option<usize>, bool) {
        let n = self.count();
        for i in 0..n {
            let r = self.tab_rect(i, n);
            if ui::contains(r, p) {
                let active = self.owner().map(|w| w.active_index() == i).unwrap_or(false);
                let show_close = active || self.ivars().hover.get() == Some(i);
                let on_close = show_close && r.size.width > 60.0 && ui::contains(Self::close_rect(r), p);
                return (Some(i), on_close);
            }
        }
        (None, false)
    }

    fn update_hover(&self, p: NSPoint) {
        let (i, close) = self.hit(p);
        let plus = ui::contains(self.plus_rect(self.count()), p);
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
        let n = w.tab_count();
        if ui::contains(self.plus_rect(n), p) {
            w.new_tab_action();
            return;
        }
        match self.hit(p) {
            (Some(i), true) => self.ivars().press_close.set(Some(i)),
            (Some(i), false) => {
                if e.modifierFlags().contains(NSEventModifierFlags::Command) {
                    return;
                }
                w.activate(i);
                let r = self.tab_rect(i, n);
                self.ivars().drag.set(Some((i, p.x - r.origin.x)));
                self.ivars().drag_x.set(r.origin.x);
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

    fn on_drag(&self, e: &NSEvent) {
        let Some((i, grab)) = self.ivars().drag.get() else { return };
        let Some(w) = self.owner() else { return };
        let n = w.tab_count();
        if n < 2 {
            return;
        }
        let p = self.point(e);
        let tw = self.tab_width(n);
        let x = (p.x - grab).clamp(0.0, (n - 1) as f64 * tw);
        self.ivars().drag_x.set(x);
        let target = ((x + tw / 2.0) / tw).floor() as usize;
        let target = target.min(n - 1);
        if target != i {
            w.move_tab(i, target);
            self.ivars().drag.set(Some((target, grab)));
        }
        self.setNeedsDisplay(true);
    }

    fn on_mouse_up(&self, e: &NSEvent) {
        let p = self.point(e);
        if let Some(i) = self.ivars().press_close.take() {
            if let (Some(j), true) = self.hit(p) {
                if i == j {
                    if let Some(w) = self.owner() { w.close_tab(i); }
                }
            }
        }
        self.ivars().drag.set(None);
        self.update_hover(p);
        self.setNeedsDisplay(true);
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

    fn draw(&self) {
        let Some(w) = self.owner() else { return };
        let tabs = w.tab_snapshot();
        let active = w.active_index();
        let n = tabs.len();
        let iv = self.ivars();
        let dragging = iv.drag.get();
        let font = ui::font(13.0);
        let order: Vec<usize> = (0..n).filter(|&i| Some(i) != dragging.map(|d| d.0)).chain(dragging.map(|d| d.0)).collect();
        for i in order {
            let t = &tabs[i];
            let mut r = self.tab_rect(i, n);
            if dragging.map(|d| d.0) == Some(i) {
                r.origin.x = iv.drag_x.get();
            }
            let is_active = i == active;
            let hovered = iv.hover.get() == Some(i);
            let bg = if dragging.map(|d| d.0) == Some(i) {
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
            let show_close = (is_active || hovered) && r.size.width > 60.0;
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
        let pr = self.plus_rect(n);
        if iv.hover_plus.get() {
            ui::fill_round(ui::centered(NSSize::new(26.0, 26.0), pr), 7.0, &rgb(0x161616));
        }
        if let Some(img) = ui::symbol("plus", 12.5, c::ICON) {
            ui::draw_image(&img, ui::centered(img.size(), pr));
        }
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
