//! Address field and its local-only suggestion dropdown.

use std::cell::{Cell, RefCell};

use objc2::rc::{Retained, Weak};
use objc2::{AnyThread, define_class, msg_send, DefinedClass, MainThreadOnly};
use objc2_app_kit::{NSEvent, NSTextField, NSTrackingArea, NSTrackingAreaOptions, NSView};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect};

use crate::ui::{self, c, rect, rgb};
use crate::window::HushWindow;

#[derive(Default)]
pub struct FieldIvars {
    pub owner: RefCell<Weak<HushWindow>>,
}

define_class!(
    #[unsafe(super(NSTextField))]
    #[thread_kind = MainThreadOnly]
    #[name = "HushUrlField"]
    #[ivars = FieldIvars]
    pub struct UrlField;

    impl UrlField {
        #[unsafe(method(becomeFirstResponder))]
        fn become_first_responder(&self) -> bool {
            let ok: bool = unsafe { msg_send![super(self), becomeFirstResponder] };
            if ok {
                if let Some(w) = self.ivars().owner.borrow().load() { w.url_focus_changed(true); }
            }
            ok
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, e: &NSEvent) {
            let was_editing = self.currentEditor().is_some();
            let _: () = unsafe { msg_send![super(self), mouseDown: e] };
            if !was_editing {
                if let Some(ed) = self.currentEditor() { unsafe { ed.selectAll(None) }; }
            }
        }
    }
);

impl UrlField {
    pub fn new(mtm: MainThreadMarker, owner: &HushWindow) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(FieldIvars::default());
        let f: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
        *f.ivars().owner.borrow_mut() = Weak::from(owner);
        f.setBordered(false);
        f.setBezeled(false);
        f.setDrawsBackground(false);
        f.setFocusRingType(objc2_app_kit::NSFocusRingType::None);
        f.setFont(Some(&ui::font(13.0)));
        f.setTextColor(Some(&rgb(c::TEXT)));
        f.setUsesSingleLineMode(true);
        if let Some(cell) = f.cell() {
            cell.setScrollable(true);
            cell.setWraps(false);
        }
        let ph = unsafe { objc2_foundation::NSAttributedString::new_with_attributes(
            &ui::ns("Search DuckDuckGo or type a URL"),
            &ui::text_attrs(&ui::font(13.0), &rgb(0x6a6a6a), false),
        ) };
        f.setPlaceholderAttributedString(Some(&ph));
        f
    }
}

#[derive(Clone)]
pub struct Row {
    pub icon: &'static str,
    pub title: String,
    pub detail: String,
    pub url: String,
}

#[derive(Default)]
pub struct SuggestIvars {
    owner: RefCell<Weak<HushWindow>>,
    pub rows: RefCell<Vec<Row>>,
    pub selected: Cell<usize>,
}

pub const ROW_H: f64 = 30.0;

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "HushSuggest"]
    #[ivars = SuggestIvars]
    pub struct SuggestView;

    impl SuggestView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool { true }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _r: NSRect) { self.draw(); }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, e: &NSEvent) {
            if let Some(i) = self.row_at(e) {
                if i != self.ivars().selected.get() { self.ivars().selected.set(i); self.setNeedsDisplay(true); }
            }
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, e: &NSEvent) {
            if let Some(i) = self.row_at(e) {
                let url = self.ivars().rows.borrow().get(i).map(|r| r.url.clone());
                if let (Some(u), Some(w)) = (url, self.ivars().owner.borrow().load()) { w.suggestion_chosen(&u); }
            }
        }
    }
);

impl SuggestView {
    pub fn new(mtm: MainThreadMarker, owner: &HushWindow) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(SuggestIvars::default());
        let v: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
        *v.ivars().owner.borrow_mut() = Weak::from(owner);
        ui::set_layer_bg(&v, 0x0b0b0b, 10.0, Some((c::BORDER, 1.0)));
        let opts = NSTrackingAreaOptions::MouseMoved | NSTrackingAreaOptions::ActiveAlways | NSTrackingAreaOptions::InVisibleRect;
        let area = unsafe { NSTrackingArea::initWithRect_options_owner_userInfo(NSTrackingArea::alloc(), NSRect::ZERO, opts, Some(&v), None) };
        v.addTrackingArea(&area);
        v.setHidden(true);
        v
    }

    fn row_at(&self, e: &NSEvent) -> Option<usize> {
        let p: NSPoint = self.convertPoint_fromView(e.locationInWindow(), None);
        let i = ((p.y - 6.0) / ROW_H).floor();
        let n = self.ivars().rows.borrow().len();
        (i >= 0.0 && (i as usize) < n).then_some(i as usize)
    }

    /// Replace the rows. The selection goes back to the first one, unless `keep_selection` keeps
    /// the row the user moved to: the same address wherever it now sits, else the first row (so
    /// Return never opens a different page than the one that was highlighted).
    pub fn set_rows(&self, rows: Vec<Row>, keep_selection: bool) {
        let mut cur = self.ivars().rows.borrow_mut();
        let picked = keep_selection.then(|| cur.get(self.ivars().selected.get()).map(|r| r.url.clone())).flatten();
        let selected = picked.and_then(|u| rows.iter().position(|r| r.url == u)).unwrap_or(0);
        *cur = rows;
        drop(cur);
        self.ivars().selected.set(selected);
        self.setNeedsDisplay(true);
    }

    pub fn move_selection(&self, delta: isize) -> Option<String> {
        let n = self.ivars().rows.borrow().len() as isize;
        if n == 0 {
            return None;
        }
        let i = (self.ivars().selected.get() as isize + delta).rem_euclid(n) as usize;
        self.ivars().selected.set(i);
        self.setNeedsDisplay(true);
        self.ivars().rows.borrow().get(i).map(|r| r.url.clone())
    }

    pub fn selected_url(&self) -> Option<String> {
        if self.isHidden() {
            return None;
        }
        self.ivars().rows.borrow().get(self.ivars().selected.get()).map(|r| r.url.clone())
    }

    fn draw(&self) {
        let rows = self.ivars().rows.borrow();
        let w = self.bounds().size.width;
        let font = ui::font(13.0);
        let dim = ui::font(12.0);
        for (i, r) in rows.iter().enumerate() {
            let y = 6.0 + i as f64 * ROW_H;
            if i == self.ivars().selected.get() {
                ui::fill_round(rect(6.0, y, w - 12.0, ROW_H), 6.0, &rgb(0x1a1a1a));
            }
            let icon = if r.icon == "favicon" {
                crate::favicon::cached(&crate::urlutil::host_of(&r.url))
            } else {
                None
            };
            let ir = rect(16.0, y + 7.0, 16.0, 16.0);
            match icon {
                Some(img) => ui::draw_image(&img, ir),
                None => {
                    let name = if r.icon == "favicon" { "globe" } else { r.icon };
                    if let Some(img) = ui::symbol(name, 12.0, c::TEXT_DIM) {
                        ui::draw_image(&img, ui::centered(img.size(), ir));
                    }
                }
            }
            let tw = ui::text_width(&r.title, &font).min(w * 0.55);
            ui::draw_text(&r.title, rect(42.0, y, tw, ROW_H), &font, &rgb(c::TEXT), true);
            if !r.detail.is_empty() {
                let x = 42.0 + tw + 10.0;
                ui::draw_text(&format!("— {}", r.detail), rect(x, y, w - x - 16.0, ROW_H), &dim, &rgb(0x7a7a7a), true);
            }
        }
    }
}
