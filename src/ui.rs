//! Small AppKit helpers: colors, symbols, text drawing, a flipped container view.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, MainThreadOnly};
use objc2_app_kit::{
    NSBezierPath, NSColor, NSFont, NSFontAttributeName, NSFontWeightRegular,
    NSForegroundColorAttributeName, NSImage, NSImageSymbolConfiguration, NSLineBreakMode,
    NSMutableParagraphStyle, NSParagraphStyleAttributeName, NSStringDrawing, NSView,
};
use objc2_foundation::{
    MainThreadMarker, NSArray, NSDictionary, NSPoint, NSRect, NSSize, NSString,
};

pub fn rgb(hex: u32) -> Retained<NSColor> {
    rgba(hex, 1.0)
}

pub fn rgba(hex: u32, a: f64) -> Retained<NSColor> {
    let r = ((hex >> 16) & 0xff) as f64 / 255.0;
    let g = ((hex >> 8) & 0xff) as f64 / 255.0;
    let b = (hex & 0xff) as f64 / 255.0;
    NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, a)
}

pub mod c {
    pub const BG: u32 = 0x000000;
    pub const TEXT: u32 = 0xf2f2f2;
    pub const TEXT_DIM: u32 = 0x9a9a9a;
    pub const ICON: u32 = 0xc8c8c8;
    pub const ICON_OFF: u32 = 0x4a4a4a;
    pub const FIELD: u32 = 0x121212;
    pub const BORDER: u32 = 0x262626;
    pub const ACCENT: u32 = 0x5b7cfa;
    pub const PRIVATE: u32 = 0xa678f0;
}

pub fn font(size: f64) -> Retained<NSFont> {
    unsafe { NSFont::systemFontOfSize_weight(size, NSFontWeightRegular) }
}

/// Symbol cache key: (name, color bits, point size).
type SymbolCache = std::collections::HashMap<(String, u64, u32), Option<Retained<NSImage>>>;

thread_local! {
    static SYMBOLS: std::cell::RefCell<SymbolCache> = Default::default();
}

/// SF Symbol rendered in a fixed color (cached).
pub fn symbol(name: &str, size: f64, color: u32) -> Option<Retained<NSImage>> {
    let key = (name.to_string(), size.to_bits(), color);
    if let Some(v) = SYMBOLS.with(|c| c.borrow().get(&key).cloned()) {
        return v;
    }
    let img = make_symbol(name, size, color);
    SYMBOLS.with(|c| c.borrow_mut().insert(key, img.clone()));
    img
}

fn make_symbol(name: &str, size: f64, color: u32) -> Option<Retained<NSImage>> {
    unsafe {
        let img = NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(name), None)?;
        let sz = NSImageSymbolConfiguration::configurationWithPointSize_weight(size, NSFontWeightRegular);
        let col = NSImageSymbolConfiguration::configurationWithPaletteColors(&NSArray::from_retained_slice(&[rgb(color)]));
        let cfg = sz.configurationByApplyingConfiguration(&col);
        img.imageWithSymbolConfiguration(&cfg)
    }
}

pub fn text_attrs(font: &NSFont, color: &NSColor, truncate: bool) -> Retained<NSDictionary<NSString, AnyObject>> {
    let ps = NSMutableParagraphStyle::new();
    ps.setLineBreakMode(if truncate { NSLineBreakMode::ByTruncatingTail } else { NSLineBreakMode::ByClipping });
    unsafe {
        let keys: [&NSString; 3] = [NSFontAttributeName, NSForegroundColorAttributeName, NSParagraphStyleAttributeName];
        let vals: [&AnyObject; 3] = [font.as_ref(), color.as_ref(), ps.as_ref()];
        NSDictionary::from_slices(&keys, &vals)
    }
}

/// Draw a single line of text vertically centered in `r`.
pub fn draw_text(s: &str, r: NSRect, font: &NSFont, color: &NSColor, truncate: bool) {
    let ns = NSString::from_str(s);
    let attrs = text_attrs(font, color, truncate);
    unsafe {
        let h = font.ascender() - font.descender();
        let rect = NSRect::new(NSPoint::new(r.origin.x, r.origin.y + (r.size.height - h) / 2.0 - 0.5), NSSize::new(r.size.width, h + 2.0));
        ns.drawInRect_withAttributes(rect, Some(&attrs));
    }
}

pub fn text_width(s: &str, font: &NSFont) -> f64 {
    let ns = NSString::from_str(s);
    let attrs = text_attrs(font, &rgb(0), false);
    unsafe { ns.sizeWithAttributes(Some(&attrs)).width }
}

pub fn fill_round(r: NSRect, radius: f64, color: &NSColor) {
    color.setFill();
    NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(r, radius, radius).fill();
}

pub fn draw_image(img: &NSImage, r: NSRect) {
    // respectFlipped so images are upright in flipped views.
    unsafe {
        let _: () = msg_send![img, drawInRect: r, fromRect: NSRect::ZERO, operation: 2usize /* sourceOver */, fraction: 1.0f64, respectFlipped: true, hints: Option::<&AnyObject>::None];
    }
}

pub fn centered(size: NSSize, in_rect: NSRect) -> NSRect {
    NSRect::new(
        NSPoint::new(
            (in_rect.origin.x + (in_rect.size.width - size.width) / 2.0).round(),
            (in_rect.origin.y + (in_rect.size.height - size.height) / 2.0).round(),
        ),
        size,
    )
}

pub fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

pub fn contains(r: NSRect, p: NSPoint) -> bool {
    p.x >= r.origin.x && p.x < r.origin.x + r.size.width && p.y >= r.origin.y && p.y < r.origin.y + r.size.height
}

define_class!(
    /// Plain container with top-left origin and a black layer.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "HushFlippedView"]
    pub struct FlippedView;

    impl FlippedView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

impl FlippedView {
    pub fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let v: Retained<Self> = unsafe { msg_send![Self::alloc(mtm), initWithFrame: frame] };
        v.setWantsLayer(true);
        v
    }
}

pub fn set_layer_bg(v: &NSView, color: u32, radius: f64, border: Option<(u32, f64)>) {
    v.setWantsLayer(true);
    if let Some(layer) = v.layer() {
        let cg = rgb(color).CGColor();
        layer.setBackgroundColor(Some(&cg));
        layer.setCornerRadius(radius);
        if let Some((bc, w)) = border {
            layer.setBorderColor(Some(&rgb(bc).CGColor()));
            layer.setBorderWidth(w);
        } else {
            layer.setBorderWidth(0.0);
        }
    }
}

pub fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}
