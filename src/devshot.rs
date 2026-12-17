//! Dev-only window screenshots (`HUSH_DEV_SCRIPT` step `shot:<path.png>`) that need no Screen Recording
//! permission: Core Animation renders the window's own layers, then each visible web view's snapshot is
//! drawn over its frame (web content lives in another process, so its layer renders empty). Child windows
//! (extension popovers) are drawn on top at their screen offset.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use block2::RcBlock;
use objc2::encode::{Encoding, RefEncode};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{msg_send, AnyThread, Message};
use objc2_app_kit::{
    NSBezierPath, NSBitmapImageFileType, NSBitmapImageRep, NSColor, NSDeviceRGBColorSpace, NSGraphicsContext, NSImage, NSView, NSWindow,
};
use objc2_foundation::{NSDictionary, NSError, NSPoint, NSRect, NSSize};
use objc2_web_kit::WKWebView;

#[repr(C)]
struct CGContext {
    _p: [u8; 0],
}
unsafe impl RefEncode for CGContext {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGContext", &[]));
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGContextSaveGState(c: *mut CGContext);
    fn CGContextRestoreGState(c: *mut CGContext);
    fn CGContextTranslateCTM(c: *mut CGContext, tx: f64, ty: f64);
    fn CGContextClipToRect(c: *mut CGContext, r: NSRect);
}

type Views = Vec<(usize, Retained<WKWebView>)>;

fn webviews(v: &NSView, out: &mut Vec<Retained<WKWebView>>) {
    if v.isHiddenOrHasHiddenAncestor() {
        return;
    }
    if let Some(wv) = v.downcast_ref::<WKWebView>() {
        out.push(wv.retain());
        return;
    }
    for s in v.subviews().iter() {
        webviews(&s, out);
    }
}

fn frame_view(w: &NSWindow) -> Option<Retained<NSView>> {
    w.contentView().and_then(|c| unsafe { c.superview() })
}

/// Writes a PNG of `win` and its visible child windows to `path` once every web view has answered,
/// then calls `done`.
pub fn shot(win: &NSWindow, path: String, done: impl FnOnce() + 'static) {
    let mut wins = vec![win.retain()];
    if let Some(kids) = win.childWindows() {
        wins.extend(kids.iter().filter(|k| k.isVisible()));
    }
    let mut views: Views = Vec::new();
    for (i, w) in wins.iter().enumerate() {
        let mut v = Vec::new();
        if let Some(f) = frame_view(w) {
            webviews(&f, &mut v);
        }
        views.extend(v.into_iter().map(|wv| (i, wv)));
    }
    if views.is_empty() {
        compose(&wins, &views, &[], &path);
        return done();
    }
    let done = Rc::new(RefCell::new(Some(Box::new(done) as Box<dyn FnOnce()>)));
    let images = Rc::new(RefCell::new(vec![None; views.len()]));
    let left = Rc::new(Cell::new(views.len()));
    let (wins, views) = (Rc::new(wins), Rc::new(views));
    for (k, (_, wv)) in views.iter().enumerate() {
        let (images, left, wins, views, path, done) = (images.clone(), left.clone(), wins.clone(), views.clone(), path.clone(), done.clone());
        let block = RcBlock::new(move |img: *mut NSImage, _e: *mut NSError| {
            images.borrow_mut()[k] = unsafe { img.as_ref() }.map(|i| i.retain());
            left.set(left.get() - 1);
            if left.get() == 0 {
                compose(&wins, &views, &images.borrow(), &path);
                if let Some(d) = done.borrow_mut().take() {
                    d();
                }
            }
        });
        unsafe { wv.takeSnapshotWithConfiguration_completionHandler(None, &block) };
    }
}

fn union(a: NSRect, b: NSRect) -> NSRect {
    let (x0, y0) = (a.origin.x.min(b.origin.x), a.origin.y.min(b.origin.y));
    let x1 = (a.origin.x + a.size.width).max(b.origin.x + b.size.width);
    let y1 = (a.origin.y + a.size.height).max(b.origin.y + b.size.height);
    NSRect::new(NSPoint::new(x0, y0), NSSize::new(x1 - x0, y1 - y0))
}

fn compose(wins: &[Retained<NSWindow>], views: &Views, images: &[Option<Retained<NSImage>>], path: &str) {
    let all = wins.iter().map(|w| w.frame()).reduce(union).expect("at least the main window");
    let scale = wins[0].backingScaleFactor();
    let (pw, ph) = ((all.size.width * scale).round() as isize, (all.size.height * scale).round() as isize);
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(), std::ptr::null_mut(), pw, ph, 8, 4, true, false, NSDeviceRGBColorSpace, 0, 0,
        )
    };
    let Some(rep) = rep else { return eprintln!("hush: shot {path}: no bitmap") };
    rep.setSize(all.size);
    let Some(gc) = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep) else { return eprintln!("hush: shot {path}: no context") };
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&gc));
    let cg: *mut CGContext = unsafe { msg_send![&gc, CGContext] };
    for (i, w) in wins.iter().enumerate() {
        let f = w.frame();
        let (ox, oy) = (f.origin.x - all.origin.x, f.origin.y - all.origin.y);
        let Some(fv) = frame_view(w) else { continue };
        let layer: Option<Retained<AnyObject>> = unsafe { msg_send![&fv, layer] };
        unsafe {
            CGContextSaveGState(cg);
            CGContextTranslateCTM(cg, ox, oy);
            if i == 0 {
                // The window's own background (no layer paints it), inside its rounded corners.
                let shape = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(NSRect::new(NSPoint::new(0.0, 0.0), f.size), 12.0, 12.0);
                NSColor::blackColor().setFill();
                shape.fill();
                shape.addClip();
                if let Some(l) = layer {
                    let _: () = msg_send![&l, renderInContext: cg];
                }
            } else if let Some(c) = w.contentView() {
                // A popover: its frosted backdrop can't be rendered, so draw a plain dark card under the content.
                let shape = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(c.frame(), 10.0, 10.0);
                NSColor::colorWithWhite_alpha(0.11, 1.0).setFill();
                shape.fill();
                NSColor::colorWithWhite_alpha(1.0, 0.18).setStroke();
                shape.stroke();
                shape.addClip();
            }
            for ((wi, wv), img) in views.iter().zip(images) {
                let (true, Some(img)) = (*wi == i, img) else { continue };
                CGContextSaveGState(cg);
                CGContextClipToRect(cg, wv.convertRect_toView(wv.visibleRect(), None));
                img.drawInRect(wv.convertRect_toView(wv.bounds(), None));
                CGContextRestoreGState(cg);
            }
            CGContextRestoreGState(cg);
        }
    }
    gc.flushGraphics();
    NSGraphicsContext::restoreGraphicsState_class();
    let data = unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) };
    let ok = data.is_some_and(|d| std::fs::write(path, d.to_vec()).is_ok());
    eprintln!("hush: shot {path} {pw}x{ph} ok={ok}");
}
