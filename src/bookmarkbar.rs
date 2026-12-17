//! Bookmarks bar under the top row: folders open menus, links open pages.

use std::cell::{Cell, RefCell};

use objc2::rc::{Retained, Weak};
use objc2::runtime::AnyObject;
use objc2::{AnyThread, define_class, msg_send, sel, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSEvent, NSEventModifierFlags, NSMenu, NSMenuItem, NSTrackingArea, NSTrackingAreaOptions, NSView,
};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString};

use crate::store::{self, Bookmark};
use crate::ui::{self, c, rect, rgb};
use crate::window::HushWindow;

struct Item {
    rect: NSRect,
    path: Vec<usize>, // index path into bookmarks root; empty = "all bookmarks" grid button
}

#[derive(Default)]
pub struct BarIvars {
    owner: RefCell<Weak<HushWindow>>,
    items: RefCell<Vec<Item>>,
    overflow: RefCell<Option<(NSRect, usize)>>, // chevron rect, first hidden child index
    hover: Cell<Option<usize>>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "HushBookmarkBar"]
    #[ivars = BarIvars]
    pub struct BookmarkBar;

    impl BookmarkBar {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool { true }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _e: Option<&NSEvent>) -> bool { true }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _r: NSRect) { self.draw(); }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, e: &NSEvent) {
            let h = self.hit(self.point(e));
            if h != self.ivars().hover.get() { self.ivars().hover.set(h); self.setNeedsDisplay(true); }
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _e: &NSEvent) { self.ivars().hover.set(None); self.setNeedsDisplay(true); }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, e: &NSEvent) { self.click(e, false); }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, e: &NSEvent) { self.click(e, true); }

        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, e: &NSEvent) {
            if let Some(b) = self.hit(self.point(e)).and_then(|i| self.bookmark_at(i)) {
                if let (Some(u), Some(w)) = (b.url, self.owner()) { w.open_in_new_tab(&u, false); }
            }
        }

        #[unsafe(method(bmOpen:))]
        fn bm_open(&self, item: &NSMenuItem) {
            let Some(w) = self.owner() else { return };
            let Some(obj) = item.representedObject() else { return };
            let Ok(s) = obj.downcast::<NSString>() else { return };
            let url = s.to_string();
            let mods = NSEvent::modifierFlags_class();
            if mods.contains(NSEventModifierFlags::Command) { w.open_in_new_tab(&url, false); } else { w.load_in_active(&url); }
        }

        #[unsafe(method(bmOpenTab:))]
        fn bm_open_tab(&self, item: &NSMenuItem) {
            if let (Some(w), Some(obj)) = (self.owner(), item.representedObject()) {
                if let Ok(s) = obj.downcast::<NSString>() { w.open_in_new_tab(&s.to_string(), true); }
            }
        }

        #[unsafe(method(bmOpenAll:))]
        fn bm_open_all(&self, item: &NSMenuItem) {
            let Some(path) = item_path(item) else { return };
            if let (Some(w), Some(b)) = (self.owner(), get(&store::bookmarks(), &path)) {
                let mut flat = vec![];
                b.flatten(&mut flat);
                for (i, x) in flat.iter().enumerate() {
                    if let Some(u) = &x.url { w.open_in_new_tab(u, i == 0); }
                }
            }
        }

        #[unsafe(method(bmDelete:))]
        fn bm_delete(&self, item: &NSMenuItem) {
            let Some(path) = item_path(item) else { return };
            let mut root = store::bookmarks();
            if remove(&mut root, &path) {
                store::set_bookmarks(root);
                crate::app::bookmarks_changed();
            }
        }
    }
);

/// Menu item payload for a bookmark path, e.g. "1/4/0". Any depth, any index.
fn path_payload(p: &[usize]) -> String {
    p.iter().map(|i| i.to_string()).collect::<Vec<_>>().join("/")
}

fn payload_path(s: &str) -> Option<Vec<usize>> {
    s.split('/').map(|x| x.parse().ok()).collect()
}

fn item_path(item: &NSMenuItem) -> Option<Vec<usize>> {
    let obj = item.representedObject()?;
    payload_path(&obj.downcast::<NSString>().ok()?.to_string())
}

pub fn get<'a>(root: &'a Bookmark, path: &[usize]) -> Option<&'a Bookmark> {
    let mut b = root;
    for &i in path {
        b = b.children.get(i)?;
    }
    Some(b)
}

fn remove(root: &mut Bookmark, path: &[usize]) -> bool {
    let Some((last, parent)) = path.split_last() else { return false };
    let mut b = root;
    for &i in parent {
        match b.children.get_mut(i) {
            Some(x) => b = x,
            None => return false,
        }
    }
    if *last < b.children.len() {
        b.children.remove(*last);
        true
    } else {
        false
    }
}

const ICON_GAP: f64 = 6.0;
const PAD: f64 = 8.0;

impl BookmarkBar {
    pub fn new(mtm: MainThreadMarker, owner: &HushWindow) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(BarIvars::default());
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

    /// Lay out items for the current width. Call after resize or bookmark changes.
    pub fn rebuild(&self) {
        let labels: Vec<String> = store::with_bookmarks(|root| root.children.iter().map(label).collect());
        let font = ui::font(13.0);
        let width = self.bounds().size.width;
        let h = self.bounds().size.height;
        let mut items = vec![Item { rect: rect(6.0, (h - 24.0) / 2.0, 28.0, 24.0), path: vec![] }];
        let mut x = 40.0;
        let mut overflow = None;
        for (i, text) in labels.iter().enumerate() {
            let w = PAD + 16.0 + if text.is_empty() { 0.0 } else { ICON_GAP + ui::text_width(text, &font).min(150.0) } + PAD;
            if x + w > width - 34.0 {
                overflow = Some((rect(width - 30.0, (h - 24.0) / 2.0, 24.0, 24.0), i));
                break;
            }
            items.push(Item { rect: rect(x, (h - 24.0) / 2.0, w, 24.0), path: vec![i] });
            x += w + 4.0;
        }
        *self.ivars().items.borrow_mut() = items;
        *self.ivars().overflow.borrow_mut() = overflow;
        self.setNeedsDisplay(true);
    }

    fn hit(&self, p: NSPoint) -> Option<usize> {
        let items = self.ivars().items.borrow();
        if let Some(i) = items.iter().position(|it| ui::contains(it.rect, p)) {
            return Some(i);
        }
        if let Some((r, _)) = *self.ivars().overflow.borrow() {
            if ui::contains(r, p) {
                return Some(usize::MAX);
            }
        }
        None
    }

    fn bookmark_at(&self, i: usize) -> Option<Bookmark> {
        let path = self.ivars().items.borrow().get(i)?.path.clone();
        if path.is_empty() {
            return None;
        }
        store::with_bookmarks(|root| get(root, &path).cloned())
    }

    fn click(&self, e: &NSEvent, right: bool) {
        let p = self.point(e);
        let Some(i) = self.hit(p) else {
            if !right {
                if let Some(win) = self.window() { win.performWindowDragWithEvent(e); }
            }
            return;
        };
        let root = store::bookmarks();
        let mtm = self.mtm();
        if i == usize::MAX {
            let first = self.ivars().overflow.borrow().map(|o| o.1).unwrap_or(0);
            let menu = NSMenu::new(mtm);
            for (j, b) in root.children.iter().enumerate().skip(first) {
                self.add_menu_item(&menu, b, vec![j]);
            }
            let r = self.ivars().overflow.borrow().unwrap().0;
            self.pop(&menu, r);
            return;
        }
        let (r, path) = {
            let items = self.ivars().items.borrow();
            (items[i].rect, items[i].path.clone())
        };
        if path.is_empty() {
            // "All bookmarks" grid button
            let menu = NSMenu::new(mtm);
            if root.children.is_empty() {
                let it = NSMenuItem::new(mtm);
                it.setTitle(&NSString::from_str("No bookmarks yet. Press ⌘D to add one."));
                it.setEnabled(false);
                menu.addItem(&it);
            }
            for (j, b) in root.children.iter().enumerate() {
                self.add_menu_item(&menu, b, vec![j]);
            }
            self.pop(&menu, r);
            return;
        }
        let Some(b) = get(&root, &path) else { return };
        if right {
            let menu = NSMenu::new(mtm);
            if let Some(u) = &b.url {
                self.item(&menu, "Open in New Tab", sel!(bmOpenTab:), Some(u));
            } else {
                self.item(&menu, "Open All in Tabs", sel!(bmOpenAll:), Some(&path_payload(&path)));
            }
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            self.item(&menu, "Delete", sel!(bmDelete:), Some(&path_payload(&path)));
            NSMenu::popUpContextMenu_withEvent_forView(&menu, e, self);
            return;
        }
        match &b.url {
            Some(u) => {
                if let Some(w) = self.owner() {
                    if e.modifierFlags().contains(NSEventModifierFlags::Command) { w.open_in_new_tab(u, false) } else { w.load_in_active(u) }
                }
            }
            None => {
                let menu = self.folder_menu(b, &path);
                self.pop(&menu, r);
            }
        }
    }

    fn pop(&self, menu: &NSMenu, r: NSRect) {
        menu.popUpMenuPositioningItem_atLocation_inView(None, NSPoint::new(r.origin.x, r.origin.y + r.size.height + 4.0), Some(self));
    }

    fn item(&self, menu: &NSMenu, title: &str, action: objc2::runtime::Sel, payload: Option<&str>) -> Retained<NSMenuItem> {
        let mtm = self.mtm();
        let it = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &NSString::from_str(title), Some(action), &NSString::new())
        };
        unsafe { it.setTarget(Some(self)) };
        if let Some(p) = payload {
            let s = NSString::from_str(p);
            unsafe { it.setRepresentedObject(Some(&*s as &AnyObject)) };
        }
        menu.addItem(&it);
        it
    }

    fn folder_menu(&self, folder: &Bookmark, path: &[usize]) -> Retained<NSMenu> {
        let mtm = self.mtm();
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        for (j, b) in folder.children.iter().enumerate() {
            let mut p = path.to_vec();
            p.push(j);
            self.add_menu_item(&menu, b, p);
        }
        if folder.children.iter().any(|b| !b.is_folder()) {
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            self.item(&menu, "Open All in Tabs", sel!(bmOpenAll:), Some(&path_payload(path)));
        }
        menu
    }

    fn add_menu_item(&self, menu: &NSMenu, b: &Bookmark, path: Vec<usize>) {
        let title = if b.name.is_empty() { b.url.clone().unwrap_or_default() } else { b.name.clone() };
        let title: String = title.chars().take(60).collect();
        match &b.url {
            Some(u) => {
                let it = self.item(menu, &title, sel!(bmOpen:), Some(u));
                let icon = crate::favicon::cached(&crate::urlutil::host_of(u)).or_else(|| ui::symbol("globe", 12.0, c::TEXT_DIM));
                if let Some(img) = icon {
                    img.setSize(NSSize::new(16.0, 16.0));
                    it.setImage(Some(&img));
                }
            }
            None => {
                let it = self.item(menu, &title, sel!(bmOpenAll:), Some(&path_payload(&path)));
                unsafe { it.setAction(None) };
                it.setSubmenu(Some(&self.folder_menu(b, &path)));
                if let Some(img) = ui::symbol("folder", 12.0, c::ICON) { it.setImage(Some(&img)); }
            }
        }
    }

    fn draw(&self) {
        store::with_bookmarks(|root| self.draw_items(root));
    }

    fn draw_items(&self, root: &Bookmark) {
        let items = self.ivars().items.borrow();
        let font = ui::font(13.0);
        let hover = self.ivars().hover.get();
        for (i, it) in items.iter().enumerate() {
            if hover == Some(i) {
                ui::fill_round(it.rect, 6.0, &rgb(0x161616));
            }
            if it.path.is_empty() {
                if let Some(img) = ui::symbol("square.grid.2x2", 13.0, c::ICON) {
                    ui::draw_image(&img, ui::centered(img.size(), it.rect));
                }
                continue;
            }
            let Some(b) = get(root, &it.path) else { continue };
            let icon_r = rect(it.rect.origin.x + PAD, it.rect.origin.y + 4.0, 16.0, 16.0);
            let img = if b.is_folder() {
                ui::symbol("folder", 13.0, c::ICON)
            } else {
                crate::favicon::cached(&crate::urlutil::host_of(b.url.as_deref().unwrap_or(""))).or_else(|| ui::symbol("globe", 12.0, c::TEXT_DIM))
            };
            if let Some(img) = img {
                let s = if b.is_folder() { img.size() } else { NSSize::new(16.0, 16.0) };
                ui::draw_image(&img, ui::centered(s, icon_r));
            }
            let lbl = label(b);
            if !lbl.is_empty() {
                let x = icon_r.origin.x + 16.0 + ICON_GAP;
                ui::draw_text(&lbl, rect(x, it.rect.origin.y, it.rect.size.width - (x - it.rect.origin.x) - PAD + 2.0, 24.0), &font, &rgb(0xdedede), true);
            }
        }
        if let Some((r, _)) = *self.ivars().overflow.borrow() {
            if hover == Some(usize::MAX) {
                ui::fill_round(r, 6.0, &rgb(0x161616));
            }
            if let Some(img) = ui::symbol("chevron.right.2", 11.0, c::ICON) {
                ui::draw_image(&img, ui::centered(img.size(), r));
            }
        }
    }
}

fn label(b: &Bookmark) -> String {
    let s: String = b.name.chars().take(40).collect();
    s
}

#[allow(dead_code)]
fn _v(_: &NSView) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_round_trip_any_depth() {
        for p in [vec![3], vec![1, 2, 3, 4], vec![1, 2, 3, 4, 5], vec![0; 18], vec![5000, 2]] {
            assert_eq!(payload_path(&path_payload(&p)), Some(p));
        }
        assert_eq!(payload_path(""), None);
        assert_eq!(payload_path("1/x"), None);
    }
}
