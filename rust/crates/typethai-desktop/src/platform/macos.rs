//! macOS backend: a CGEventTap (needs the Accessibility permission), CGEventKeyboardSetUnicodeString injection, a
//! non-activating NSPanel bubble at the caret (AXFocusedUIElement + AXSelectedTextRange + AXBoundsForRange, mouse
//! fallback), secure-input skip (IsSecureEventInputEnabled / AXSecureTextField), input-source switch to Thai/ABC after applying (TISSelectInputSource), tray.
#![allow(non_upper_case_globals)]
use crate::{app::{hotkey_for, App}, backspace::DeleteUnit, bridge::{self, UiMsg}, engine::{Action, Arrow, Boundary, Hotkey, InputLang, Key}, inputsrc::{fits, pick, Source}, keys::mac_keycode_to_us, placement::{Anchor, Rect}, rewrite};
use core_foundation::base::CFRange;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};
use super::field::{self, Field};
use super::follow;
use std::sync::atomic::Ordering;
use core_foundation::base::{CFRelease, CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::array::CFArrayRef;
mod bubble;
mod focus;
mod preview;
use core_foundation::runloop::{kCFRunLoopCommonModes, CFRunLoop, CFRunLoopTimer, CFRunLoopTimerRef};
use core_foundation::string::{CFString, CFStringRef};
use core_graphics::event::{CGEvent, CGEventField, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType, CallbackResult, EventField};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::{CGPoint, CGRect};
use objc2::rc::autoreleasepool;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{NSPasteboard, NSPasteboardItem, NSPasteboardTypeString};
use objc2_foundation::{NSArray, NSData, NSString};
use std::cell::RefCell;
use std::ffi::c_void;

const MAGIC: i64 = 0x5454_4841;
type AXUIElementRef = *const c_void;
#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
    fn AXUIElementGetTypeID() -> core_foundation::base::CFTypeID;
    fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    fn AXUIElementSetAttributeValue(e: AXUIElementRef, attr: CFStringRef, value: CFTypeRef) -> i32;
    fn AXUIElementSetMessagingTimeout(e: AXUIElementRef, secs: f32) -> i32;
    fn AXIsProcessTrusted() -> bool;
    fn AXUIElementCopyAttributeValue(e: AXUIElementRef, attr: CFStringRef, value: *mut CFTypeRef) -> i32;
    fn AXUIElementCopyMultipleAttributeValues(e: AXUIElementRef, names: CFArrayRef, options: u32, values: *mut CFArrayRef) -> i32;
    fn AXValueGetTypeID() -> core_foundation::base::CFTypeID;
    fn AXValueGetType(v: CFTypeRef) -> u32;
    fn AXUIElementIsAttributeSettable(e: AXUIElementRef, attr: CFStringRef, settable: *mut u8) -> i32;
    fn AXUIElementCopyParameterizedAttributeValue(e: AXUIElementRef, attr: CFStringRef, param: CFTypeRef, value: *mut CFTypeRef) -> i32;
    fn AXValueGetValue(v: CFTypeRef, ty: u32, out: *mut c_void) -> bool;
    fn AXValueCreate(ty: u32, ptr: *const c_void) -> CFTypeRef;
    static kAXTrustedCheckOptionPrompt: CFStringRef;
    fn CGEventTapEnable(tap: *const c_void, enable: bool);
}
#[link(name = "Carbon", kind = "framework")]
extern "C" {
    fn IsSecureEventInputEnabled() -> bool;
    fn TISCopyCurrentKeyboardInputSource() -> *const c_void;
    fn TISGetInputSourceProperty(src: *const c_void, key: CFStringRef) -> *const c_void;
    fn TISCreateInputSourceList(props: CFDictionaryRef, include_all: bool) -> CFArrayRef;
    fn TISSelectInputSource(src: *const c_void) -> i32;
    static kTISPropertyInputSourceID: CFStringRef;
    static kTISPropertyLocalizedName: CFStringRef;
    static kTISPropertyInputSourceIsASCIICapable: CFStringRef;
    static kTISPropertyInputSourceIsSelectCapable: CFStringRef;
    static kTISPropertyInputSourceCategory: CFStringRef;
    static kTISCategoryKeyboardInputSource: CFStringRef;
}
const kAXValueCGPointType: u32 = 1;
const kAXValueCGSizeType: u32 = 2;
const kAXValueCGRectType: u32 = 3;
const kAXValueCFRangeType: u32 = 4;

struct State { app: App, worker: rewrite::Worker, last_pid: i64, tap_port: *const c_void, follow: follow::Follow, bubble: bubble::Bubble,
    pause: Option<CFRunLoopTimer>,
    keys: focus::Keys, preview: Option<preview::Pending>,
    gate: field::Gate, ax: std::sync::mpsc::SyncSender<AxJob>, field_rx: Option<Receiver<Field>>,
    /// The bubble's focus watch (`field::Watch`) and its look in flight.
    watch: field::Watch, watch_rx: Option<Receiver<Field>>,
    /// When the next look at focus is due, and whether a keystroke armed it (a click, an app switch or a key may have
    /// moved focus, and the handler that saw the trigger cannot wait for AX).
    badge_due: Option<(std::time::Instant, bool)>,
    /// The event tap, kept for as long as this thread runs; None while macOS refuses to make one (no Accessibility).
    tap: Option<CGEventTap<'static>>,
    /// When the tap was last tried while it was refused (once a second at most).
    tap_try: Option<std::time::Instant> }
thread_local! { static ST: RefCell<Option<State>> = const { RefCell::new(None) }; static TX: RefCell<Option<Sender<UiMsg>>> = const { RefCell::new(None) }; }
fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> { ST.with(|s| s.try_borrow_mut().ok().and_then(|mut s| s.as_mut().map(f))) }

// ---------- AX helpers ----------
unsafe fn ax_attr(e: AXUIElementRef, name: &str) -> Option<CFType> {
    let mut v: CFTypeRef = std::ptr::null(); let n = CFString::new(name);
    if AXUIElementCopyAttributeValue(e, n.as_concrete_TypeRef(), &mut v) == 0 && !v.is_null() { Some(CFType::wrap_under_create_rule(v)) } else { None }
}
unsafe fn ax_settable(e: AXUIElementRef, name: &str) -> bool {
    let mut b = 0u8; let n = CFString::new(name);
    AXUIElementIsAttributeSettable(e, n.as_concrete_TypeRef(), &mut b) == 0 && b != 0
}
unsafe fn focused() -> Option<CFType> { let sys = AXUIElementCreateSystemWide(); let r = ax_attr(sys, "AXFocusedUIElement"); CFRelease(sys as CFTypeRef); r }
unsafe fn secure_now() -> bool {
    if IsSecureEventInputEnabled() { return true }
    let Some(f) = focused() else { return false };
    ax_attr(f.as_CFTypeRef() as AXUIElementRef, "AXSubrole").and_then(|s| s.downcast::<CFString>()).map(|s| s.to_string() == "AXSecureTextField").unwrap_or(false)
}
unsafe fn input_source_is_thai() -> bool {
    let src = TISCopyCurrentKeyboardInputSource(); if src.is_null() { return false }
    let id = TISGetInputSourceProperty(src, kTISPropertyInputSourceID);
    let thai = !id.is_null() && CFString::wrap_under_get_rule(id as CFStringRef).to_string().to_lowercase().contains("thai");
    CFRelease(src as CFTypeRef); thai
}
unsafe fn tis_str(src: *const c_void, key: CFStringRef) -> String {
    let v = TISGetInputSourceProperty(src, key); if v.is_null() { String::new() } else { CFString::wrap_under_get_rule(v as CFStringRef).to_string() }
}
unsafe fn tis_bool(src: *const c_void, key: CFStringRef) -> bool {
    let v = TISGetInputSourceProperty(src, key); !v.is_null() && CFBoolean::wrap_under_get_rule(v as _) == CFBoolean::true_value()
}
/// Enabled keyboard input sources (read-only), with their TIS objects for selection.
unsafe fn tis_sources() -> Vec<(Source, CFType)> {
    let props = CFDictionary::from_CFType_pairs(&[(CFString::wrap_under_get_rule(kTISPropertyInputSourceCategory), CFString::wrap_under_get_rule(kTISCategoryKeyboardInputSource).as_CFType())]);
    let list = TISCreateInputSourceList(props.as_concrete_TypeRef(), false); if list.is_null() { return vec![] }
    let arr: core_foundation::array::CFArray<CFType> = core_foundation::array::CFArray::wrap_under_create_rule(list);
    arr.iter().map(|o| { let p = o.as_CFTypeRef();
        (Source { id: tis_str(p, kTISPropertyInputSourceID), name: tis_str(p, kTISPropertyLocalizedName), ascii: tis_bool(p, kTISPropertyInputSourceIsASCIICapable), selectable: tis_bool(p, kTISPropertyInputSourceIsSelectCapable) }, o.clone())
    }).collect()
}
pub fn input_sources() -> Vec<Source> { unsafe { tis_sources().into_iter().map(|(s, _)| s).collect() } }
/// Main thread only (see `bridge::INPUT_THAI`): make a switch the tap asked for, then publish the current source. A
/// change (the user's or ours) asks the tap thread for the badge, as the caret is read there.
pub fn sync_input_source() {
    static WATCH: std::sync::Mutex<crate::badge::Watch> = std::sync::Mutex::new(crate::badge::Watch::new());
    let req = bridge::REQ_SWITCH_INPUT.lock().unwrap().take();
    let thai = unsafe { if let Some(lang) = req { switch_input(lang) } input_source_is_thai() };
    bridge::INPUT_THAI.store(thai, Ordering::SeqCst);
    if let Some(lang) = WATCH.lock().unwrap().see(0, thai) { *bridge::REQ_BADGE.lock().unwrap() = Some(lang) }
}
/// Switch to the installed source fitting `lang`, unless the current one already fits. Warns once per language if none.
unsafe fn switch_input(lang: InputLang) {
    let cur = TISCopyCurrentKeyboardInputSource();
    if !cur.is_null() {
        let fit = fits(&tis_str(cur, kTISPropertyInputSourceID), tis_bool(cur, kTISPropertyInputSourceIsASCIICapable), lang);
        CFRelease(cur as CFTypeRef); if fit { return }
    }
    let all = tis_sources();
    let srcs: Vec<Source> = all.iter().map(|(s, _)| s.clone()).collect();
    match pick(&srcs, lang) {
        Some(t) => { if let Some((_, o)) = all.iter().find(|(s, _)| s.id == t.id) { TISSelectInputSource(o.as_CFTypeRef()); } }
        None => { static WARNED: std::sync::Once = std::sync::Once::new(); WARNED.call_once(|| eprintln!("typeThai: no enabled {lang:?} input source to switch to (add one in System Settings > Keyboard > Input Sources)")); }
    }
}

// ---------- injection ----------
fn post_key(src: &CGEventSource, code: u16, down: bool, flags: CGEventFlags) {
    if let Ok(e) = CGEvent::new_keyboard_event(src.clone(), code, down) { e.set_flags(flags); e.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, MAGIC); e.post(CGEventTapLocation::Session); }
}
fn tap(src: &CGEventSource, code: u16) { post_key(src, code, true, CGEventFlags::CGEventFlagNull); post_key(src, code, false, CGEventFlags::CGEventFlagNull); }
/// Cmd+`code` with exactly the Command flag: a Private source, so the Ctrl+Option still held from the hotkey never leaks in.
fn command(code: u16) {
    let Ok(src) = CGEventSource::new(CGEventSourceStateID::Private) else { return };
    post_key(&src, code, true, CGEventFlags::CGEventFlagCommand); post_key(&src, code, false, CGEventFlags::CGEventFlagCommand);
}
fn inject(delete: usize, insert: &str, then: Option<Boundary>) {
    let Ok(src) = CGEventSource::new(CGEventSourceStateID::Private) else { return };
    for _ in 0..delete { tap(&src, 0x33); }
    let u: Vec<u16> = insert.encode_utf16().collect();
    for chunk in u.chunks(16) { // CGEventKeyboardSetUnicodeString handles <= 20 UTF-16 units per event
        for down in [true, false] { if let Ok(e) = CGEvent::new_keyboard_event(src.clone(), 0, down) {
            e.set_flags(CGEventFlags::CGEventFlagNull); e.set_string_from_utf16_unchecked(chunk); e.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, MAGIC); e.post(CGEventTapLocation::Session);
        } }
    }
    match then { Some(Boundary::Space) => tap(&src, 0x31), Some(Boundary::Enter) => tap(&src, 0x24), Some(Boundary::Tab) => tap(&src, 0x30), None => {} }
}

// ---------- bubble (drawn by the gpui UI thread; we only send it the items + where the text is) ----------
unsafe fn ax_rect_value(v: &CFType) -> Option<CGRect> {
    let mut r = CGRect::new(&CGPoint::new(0.0, 0.0), &core_graphics::geometry::CGSize::new(0.0, 0.0));
    if AXValueGetValue(v.as_CFTypeRef(), kAXValueCGRectType, &mut r as *mut _ as *mut c_void) { Some(r) } else { None }
}
unsafe fn bounds_for(fe: AXUIElementRef, loc: isize, len: isize) -> Option<CGRect> {
    let range = CFRange { location: loc, length: len };
    let param = AXValueCreate(kAXValueCFRangeType, &range as *const _ as *const c_void); if param.is_null() { return None }
    let param = CFType::wrap_under_create_rule(param);
    let mut v: CFTypeRef = std::ptr::null(); let n = CFString::new("AXBoundsForRange");
    if AXUIElementCopyParameterizedAttributeValue(fe, n.as_concrete_TypeRef(), param.as_CFTypeRef(), &mut v) != 0 || v.is_null() { return None }
    ax_rect_value(&CFType::wrap_under_create_rule(v)).filter(|r| r.size.height > 0.0 && (r.origin.x != 0.0 || r.origin.y != 0.0))
}
/// Chromium and WebKit text: the caret from the selected text-marker range. Their `AXBoundsForRange` can answer a
/// zero-size rect at x 0 (Electron apps such as Grok Bot), while this API gives the real position.
unsafe fn marker_caret(fe: AXUIElementRef) -> Option<Rect> {
    let tm = ax_attr(fe, "AXSelectedTextMarkerRange")?;
    let mut v: CFTypeRef = std::ptr::null(); let n = CFString::new("AXBoundsForTextMarkerRange");
    if AXUIElementCopyParameterizedAttributeValue(fe, n.as_concrete_TypeRef(), tm.as_CFTypeRef(), &mut v) != 0 || v.is_null() { return None }
    let r = ax_rect_value(&CFType::wrap_under_create_rule(v)).filter(|r| r.size.height > 0.0 && (r.origin.x != 0.0 || r.origin.y != 0.0))?;
    Some(Rect::new(r.origin.x + r.size.width, r.origin.y, 1.0, r.size.height))
}
// ---------- caret lookup ----------
/// Frontmost app: (pid, bundle id, name).
fn frontmost() -> Option<(i32, String, String)> {
    #[allow(unused_unsafe)]
    unsafe {
        let ws = objc2_app_kit::NSWorkspace::sharedWorkspace();
        let app = ws.frontmostApplication()?;
        Some((app.processIdentifier(), app.bundleIdentifier().map(|s| s.to_string()).unwrap_or_default(), app.localizedName().map(|s| s.to_string()).unwrap_or_default()))
    }
}
/// The tap and the focus timer must compare the same app identity. A missing
/// event target is not a process: storing it would make the settled look
/// after Tab-down reset the held key even when focus never moved.
fn key_pid(target: i64, front: impl FnOnce() -> Option<i32>) -> Option<i64> {
    if target > 0 { return Some(target) }
    front().filter(|&pid| pid > 0).map(i64::from)
}
/// Bundle id and display name of the resolved process; empty when unknown.
fn app_of(pid: i64) -> (String, String) {
    autoreleasepool(|_| {
        let app = objc2_app_kit::NSRunningApplication::runningApplicationWithProcessIdentifier(pid as i32);
        let Some(a) = app else { return (String::new(), String::new()) };
        (a.bundleIdentifier().map(|s| s.to_string()).unwrap_or_default(), a.localizedName().map(|s| s.to_string()).unwrap_or_default())
    })
}
fn is_chromium_browser(bundle: &str) -> bool {
    ["com.google.Chrome", "org.chromium", "com.brave.Browser", "com.microsoft.edgemac", "company.thebrowser", "com.vivaldi", "com.operasoftware"].iter().any(|b| bundle.starts_with(b))
}
static ENABLED: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());
/// Pids whose AX tree is built on request: Electron (took AXManualAccessibility) and Chromium browsers.
static LAZY: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());
fn lazy_tree(pid: i32) -> bool { LAZY.lock().unwrap().contains(&pid) }
/// Chromium / Electron build their accessibility tree only on request: set AXManualAccessibility (Electron: Slack,
/// VS Code, Discord, …; ignored by native apps) and, for Chromium browsers only, AXEnhancedUserInterface
/// (it changes window animations elsewhere, so not set for every app). Once per pid.
unsafe fn enable_ax_tree(app: AXUIElementRef, pid: i32, bundle: &str) {
    let mut done = ENABLED.lock().unwrap();
    if done.contains(&pid) { return }
    done.push(pid); if done.len() > 64 { done.remove(0); }
    let t = CFBoolean::true_value();
    let r1 = AXUIElementSetAttributeValue(app, CFString::new("AXManualAccessibility").as_concrete_TypeRef(), t.as_CFTypeRef());
    let r2 = if is_chromium_browser(bundle) { AXUIElementSetAttributeValue(app, CFString::new("AXEnhancedUserInterface").as_concrete_TypeRef(), t.as_CFTypeRef()) } else { 1 };
    if r1 == 0 || is_chromium_browser(bundle) { let mut l = LAZY.lock().unwrap(); l.push(pid); if l.len() > 64 { l.remove(0); } }
    eprintln!("typethai: AX tree enable pid {pid} {bundle}: AXManualAccessibility={} AXEnhancedUserInterface={}", r1 == 0, if is_chromium_browser(bundle) { (r2 == 0).to_string() } else { "n/a".into() });
}
/// The app's AX element (release it), with a short messaging timeout and its AX tree switched on.
unsafe fn app_element(pid: i32, bundle: &str) -> AXUIElementRef { let e = AXUIElementCreateApplication(pid); if e.is_null() { return e } AXUIElementSetMessagingTimeout(e, 0.25); enable_ax_tree(e, pid, bundle); e }
/// Optional work never queues behind or ahead of a key. Bound the queue too:
/// clients that stop replying must not accumulate work on every focus change.
type AxJob = Box<dyn FnOnce() + Send>;
fn ax_worker() -> std::sync::mpsc::SyncSender<AxJob> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<AxJob>(4);
    let _ = std::thread::Builder::new().name("typethai-ax".into()).spawn(move || for job in rx { job() });
    tx
}
fn background_field(st: &State) -> Option<Receiver<Field>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let pid = st.last_pid;
    st.ax.try_send(Box::new(move || {
        let field = focus::background(pid);
        let _ = tx.send(field);
    })).ok()?;
    Some(rx)
}
/// The next key picks the reply up (`field_collect`).
fn field_refresh(st: &mut State) {
    st.field_rx = background_field(st);
    if st.field_rx.is_none() { st.gate.answer(None, Instant::now()) }
}
/// Takes the off-thread reply if it is in; never waits (see `Gate::must_ask`).
fn field_collect(st: &mut State) {
    let Some(rx) = st.field_rx.take() else { return };
    match rx.try_recv() {
        Ok(f) => st.gate.answer(Some(f), Instant::now()),
        Err(std::sync::mpsc::TryRecvError::Empty) => st.field_rx = Some(rx),
        Err(std::sync::mpsc::TryRecvError::Disconnected) => st.gate.answer(None, Instant::now()),
    }
}
/// Focused element: system-wide AXFocusedUIElement, else the frontmost app's AXFocusedUIElement.
unsafe fn focused_element(app: Option<AXUIElementRef>) -> Option<CFType> {
    focused().or_else(|| app.and_then(|a| ax_attr(a, "AXFocusedUIElement")))
}
unsafe fn ax_point(v: &CFType) -> Option<CGPoint> { let mut pt = CGPoint::new(0.0, 0.0); if AXValueGetValue(v.as_CFTypeRef(), kAXValueCGPointType, &mut pt as *mut _ as *mut c_void) { Some(pt) } else { None } }
unsafe fn ax_size(v: &CFType) -> Option<core_graphics::geometry::CGSize> { let mut s = core_graphics::geometry::CGSize::new(0.0, 0.0); if AXValueGetValue(v.as_CFTypeRef(), kAXValueCGSizeType, &mut s as *mut _ as *mut c_void) { Some(s) } else { None } }
unsafe fn selected_range(fe: AXUIElementRef) -> Option<CFRange> {
    let rv = ax_attr(fe, "AXSelectedTextRange")?;
    let mut range = CFRange { location: 0, length: 0 };
    AXValueGetValue(rv.as_CFTypeRef(), kAXValueCFRangeType, &mut range as *mut _ as *mut c_void).then_some(range)
}
/// Caret rect from the selected range. See `placement::caret_top` for the one-line AppKit correction.
unsafe fn caret_rect(fe: AXUIElementRef) -> Option<(Rect, &'static str)> {
    let range = selected_range(fe)?;
    if range.length > 0 {
        if let Some(r) = bounds_for(fe, range.location + range.length - 1, 1) {
            return Some((Rect::new(r.origin.x + r.size.width, r.origin.y, 1.0, r.size.height), "range-end"));
        }
    }
    let zero = bounds_for(fe, range.location, 0);
    let prev = if range.location > 0 { bounds_for(fe, range.location - 1, 1) } else { None };
    let next = bounds_for(fe, range.location, 1);
    let glyphs: Vec<f64> = [prev, next].into_iter().flatten().map(|r| r.origin.y).collect();
    if let Some(z) = zero {
        let y = crate::placement::caret_top(z.origin.y, &glyphs);
        let h = [prev, next].into_iter().flatten().find(|r| (r.origin.y - y).abs() < 0.5).map(|r| r.size.height).unwrap_or(z.size.height);
        let how = if (y - z.origin.y).abs() < 0.5 { "range-0" } else { "glyph-line" };
        return Some((Rect::new(z.origin.x, y, 1.0, h), how));
    }
    prev.map(|r| (Rect::new(r.origin.x + r.size.width, r.origin.y, 1.0, r.size.height), "prev-char"))
        .or_else(|| next.map(|r| (Rect::new(r.origin.x, r.origin.y, 1.0, r.size.height), "next-char")))
        .or_else(|| marker_caret(fe).map(|r| (r, "text-marker")))
}
/// Caret rect + focused element frame + mouse (global top-left points), plus a description of what was found.
pub fn caret_anchor() -> (Anchor, String) {
    unsafe {
        let mut a = Anchor { caret: None, field: None, mouse: mouse_location() };
        let fm = frontmost();
        let app = fm.as_ref().map(|(pid, b, _)| app_element(*pid, b));
        let appname = fm.as_ref().map(|(_, b, n)| format!("{n} ({b})")).unwrap_or_else(|| "?".into());
        let mut how = "no-focused-element";
        if let Some(f) = focused_element(app) {
            let fe = f.as_CFTypeRef() as AXUIElementRef;
            if let (Some(p), Some(sz)) = (ax_attr(fe, "AXPosition").and_then(|v| ax_point(&v)), ax_attr(fe, "AXSize").and_then(|v| ax_size(&v))) {
                a.field = Some(Rect::new(p.x, p.y, sz.width, sz.height));
            }
            how = "no-caret-bounds";
            if let Some((mut c, mut h)) = caret_rect(fe) {
                // No neighboring glyph (empty field): AppKit's empty range still sits one line above the frame.
                if let Some(f) = a.field {
                    if c.bottom() <= f.y + 1.0 && c.y + c.h < f.bottom() { c = Rect::new(c.x, c.y + c.h, c.w, c.h); h = "above-field"; }
                }
                let mons = crate::ui::native::monitors_any_thread();
                if crate::placement::plausible_caret(c, a.field, &mons) { a.caret = Some(c); how = h } else { how = "caret-implausible" }
            }
        }
        // nothing to go by (Electron with its tree off): the click that focused the input, if it was in this window
        if a.caret.is_none() && a.field.is_none() {
            let win = app.and_then(|e| ax_attr(e, "AXFocusedWindow")).and_then(|w| { let w = w.as_CFTypeRef() as AXUIElementRef;
                let (p, sz) = (ax_attr(w, "AXPosition").and_then(|v| ax_point(&v))?, ax_attr(w, "AXSize").and_then(|v| ax_size(&v))?); Some(Rect::new(p.x, p.y, sz.width, sz.height)) });
            a.mouse = crate::placement::pointer_at(*LAST_CLICK.lock().unwrap(), win, a.mouse);
        }
        if let Some(e) = app { CFRelease(e as CFTypeRef); }
        let src = crate::placement::source_of(&a, &crate::placement::Opts::default()).map(|s| s.name()).unwrap_or("none");
        (a, format!("app={appname} source={src} ({how}) caret={:?} field={:?} mouse={:?}", a.caret, a.field, a.mouse))
    }
}
pub fn ax_trusted() -> bool { unsafe { AXIsProcessTrusted() } }
/// Where the last click outside the bubble landed (global top-left points).
static LAST_CLICK: std::sync::Mutex<Option<(f64, f64)>> = std::sync::Mutex::new(None);
fn mouse_location() -> Option<(f64, f64)> {
    let s = CGEventSource::new(CGEventSourceStateID::CombinedSessionState).ok()?; let e = CGEvent::new(s).ok()?; let p = e.location(); Some((p.x, p.y))
}
fn send(m: UiMsg) {
    TX.with(|t| if let Some(t) = t.borrow().as_ref() {
        let wake = matches!(m, UiMsg::Show { .. } | UiMsg::Hide);
        if t.send(m).is_ok() && wake { crate::ui::wake_rail(); }
    })
}
/// Schedule the caret re-reads. The event tap runs before the focused app lays out the new glyph, so the first AX
/// rect is still the previous caret; later samples land on it.
fn arm_caret_follow(st: &mut State) { st.follow.arm(std::time::Instant::now()) }
fn run_actions(st: &mut State, acts: Vec<Action>) {
    for a in acts { match a {
        Action::Replace { delete, insert, then } => inject(delete, &insert, then),
        Action::SwitchInput(l) => *bridge::REQ_SWITCH_INPUT.lock().unwrap() = Some(l),
        Action::Select(i) => st.bubble.update(UiMsg::Select(i)),
        Action::Focus(f) => st.bubble.update(UiMsg::Focus(f)),
        Action::SpaceKey(on) => st.bubble.update(UiMsg::SpaceKey(on)),
        Action::Cycle(c) => st.bubble.update(UiMsg::Cycle(c)),
        Action::ShowBubble(items) => {
            st.bubble.update(UiMsg::show(items, st.app.engine.opts.bubble, Anchor::default()));
            // the tap sees the key before the app moves its caret
            arm_caret_follow(st);
        }
        Action::HideBubble => { bridge::set_geom(None); st.bubble.update(UiMsg::Hide) }
        Action::Rewrite(job) => st.worker.submit(job),
        Action::Badge(on) => if on { preview::request(st, preview::Request::Badge { pin: true }) } else { send(UiMsg::UnpinBadge) },
        Action::Hold(Some(hold)) if !st.app.engine.bubble_visible() => preview::request(st, preview::Request::Hold(hold)),
        Action::Hold(hold) => { preview::cancel_hold(st); st.bubble.update(UiMsg::Hold { hold, anchor: None }) }
    } }
}

// ---------- rewrite: selection + clipboard, on the desk thread ----------
struct MacHost;
impl rewrite::Host for MacHost {
    /// Every pasteboard item as its (type, bytes) pairs.
    type Snap = Vec<Vec<(String, Vec<u8>)>>;
    fn is_secure(&mut self) -> bool { unsafe { secure_now() } }
    fn selection_via_accessibility(&mut self) -> Option<String> {
        autoreleasepool(|_| unsafe {
            let app = frontmost().map(|(pid, b, _)| app_element(pid, &b));
            let r = focused_element(app).and_then(|f| {
                let fe = f.as_CFTypeRef() as AXUIElementRef;
                let t = ax_attr(fe, "AXSelectedText")?.downcast::<CFString>()?.to_string();
                // an empty AXSelectedText over a non-empty range means the app does not expose the text
                (!t.is_empty() || selected_range(fe).is_none_or(|r| r.length == 0)).then_some(t)
            });
            if let Some(e) = app { CFRelease(e as CFTypeRef); }
            r
        })
    }
    fn clip_seq(&mut self) -> u64 { NSPasteboard::generalPasteboard().changeCount() as u64 }
    fn clip_snapshot(&mut self) -> Self::Snap {
        autoreleasepool(|_| NSPasteboard::generalPasteboard().pasteboardItems().map(|items| items.iter().map(|it| it.types().iter().filter_map(|t| Some((t.to_string(), it.dataForType(&t)?.to_vec()))).collect()).collect()).unwrap_or_default())
    }
    fn clip_restore(&mut self, s: Self::Snap) {
        autoreleasepool(|_| {
            let items: Vec<_> = s.iter().map(|pairs| { let it = NSPasteboardItem::new(); for (t, d) in pairs { it.setData_forType(&NSData::with_bytes(d), &NSString::from_str(t)); } ProtocolObject::from_retained(it) }).collect();
            let pb = NSPasteboard::generalPasteboard(); pb.clearContents(); if !items.is_empty() { pb.writeObjects(&NSArray::from_retained_slice(&items)); }
        })
    }
    fn clip_read_text(&mut self) -> Option<String> { autoreleasepool(|_| NSPasteboard::generalPasteboard().stringForType(unsafe { NSPasteboardTypeString }).map(|s| s.to_string())) }
    fn clip_write_transient(&mut self, text: &str) {
        // nspasteboard.org markers: clipboard managers skip transient and concealed items
        autoreleasepool(|_| {
            let it = NSPasteboardItem::new(); it.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString });
            for marker in ["org.nspasteboard.TransientType", "org.nspasteboard.ConcealedType"] { it.setData_forType(&NSData::new(), &NSString::from_str(marker)); }
            let pb = NSPasteboard::generalPasteboard(); pb.clearContents(); pb.writeObjects(&NSArray::from_retained_slice(&[ProtocolObject::from_retained(it)]));
        })
    }
    fn post_copy(&mut self) { command(0x08) }
    fn post_paste(&mut self) { command(0x09) }
    fn pause(&mut self, ms: u64) { std::thread::sleep(std::time::Duration::from_millis(ms)) }
}

// ---------- event tap ----------
fn translate(code: u16, flags: u64) -> Option<Key> {
    let (shift, ctrl, alt, cmd, caps) = (flags & 0x20000 != 0, flags & 0x40000 != 0, flags & 0x80000 != 0, flags & 0x100000 != 0, flags & 0x10000 != 0);
    if ctrl && alt { if let Some(h) = mac_keycode_to_us(code, false, false).and_then(hotkey_for) { return Some(Key::Hotkey(h)) } }
    if code == 0x33 && cmd { return Some(Key::LineDelete) }
    if code == 0x33 && alt && !ctrl { return Some(Key::WordDelete) }
    if ctrl && !alt && !cmd && !shift { if let Some(d @ '1'..='3') = mac_keycode_to_us(code, false, false) { return Some(Key::PickRow(d as usize - '1' as usize)) } }
    if ctrl || alt || cmd { return Some(Key::Nav) }
    Some(match code {
        0x33 => Key::Backspace, 0x31 => Key::Boundary(Boundary::Space), 0x24 | 0x4C => Key::Boundary(Boundary::Enter),
        0x30 => if shift { Key::TabBack } else { Key::Tab }, // Shift+Tab: back through the options a Tab tap is in, else reverse focus
        0x35 => Key::Esc,
        0x7E if shift => Key::SelectPrev, 0x7D if shift => Key::SelectNext,
        0x7E => Key::Arrow(Arrow::Up), 0x7D => Key::Arrow(Arrow::Down), 0x7B if !shift => Key::Arrow(Arrow::Left), 0x7C if !shift => Key::Arrow(Arrow::Right),
        c => match mac_keycode_to_us(c, shift, caps) { Some(ch) => Key::Char(ch), None => Key::Nav },
    })
}
fn touch(st: &mut State) {
    st.field_rx = None;
    let now = Instant::now();
    st.gate.answer(None, now);
    st.gate.touch(now);
}
fn check_key(st: &mut State, pid: i64, first: bool) -> bool {
    st.field_rx = None;
    let Some((field, changed)) = st.keys.ask(pid) else {
        st.gate.reset();
        return false
    };
    st.gate.answer(Some(field), Instant::now());
    // A boundary or an accept belongs to the previous element. A first
    // letter may start afresh in the new one, without the previous context.
    if field == Field::NotText || (changed && !first) || unsafe { IsSecureEventInputEnabled() } { return false }
    if changed { let a = st.app.engine.reset(); run_actions(st, a); }
    true
}
fn on_event(ty: CGEventType, e: &CGEvent) -> CallbackResult {
    if e.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA) == MAGIC { return CallbackResult::Keep }
    // back on first, whatever else is going on: a tap left off would see no key for the rest of the session
    if matches!(ty, CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput) {
        let port = TAP_PORT.load(Ordering::SeqCst); if !port.is_null() { unsafe { CGEventTapEnable(port, true) } }
    }
    let r = with(|st| match ty {
        CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput => { tap_disabled(st, matches!(ty, CGEventType::TapDisabledByTimeout)); false }
        CGEventType::LeftMouseDown | CGEventType::RightMouseDown | CGEventType::OtherMouseDown => {
            let p = e.location();
            match bridge::geom().filter(|_| st.bubble.presented()).and_then(|g| g.hit(p.x, p.y, e.get_flags().bits() & 0x20000 != 0)) {
                // on the bubble: swallow so the click never reaches (or focuses) it; a left click on an option applies it,
                // on a thumb rates it, on the download chip it is what the tray's update item does right now
                Some(hit) => {
                    if matches!(hit, bridge::Hit::Update) && matches!(ty, CGEventType::LeftMouseDown) { bridge::REQ_UPDATE_CLICK.store(true, Ordering::SeqCst) }
                    else if let (CGEventType::LeftMouseDown, Some(k)) = (ty, hit.key()) {
                        seen_input(st);
                        if !check_key(st, st.last_pid, false) { let a = st.app.engine.reset(); run_actions(st, a); return false }
                        let o = st.app.engine.on_key(k); run_actions(st, o.actions); st.app.maybe_save(); }
                    true
                }
                None => { *LAST_CLICK.lock().unwrap() = Some((p.x, p.y)); touch(st); seen_input(st); arm_focus_look(st, false); arm_caret_follow(st); let a = st.app.engine.reset(); run_actions(st, a); false }
            }
        }
        // Shift is a modifier: pressing or releasing it alone is a flags change, never a KeyDown/KeyUp. The bubble shows
        // its thumbs while it is held
        CGEventType::FlagsChanged => { bridge::SHIFT_HELD.store(e.get_flags().bits() & 0x20000 != 0, Ordering::SeqCst); false }
        CGEventType::KeyDown | CGEventType::KeyUp => {
            // every keystroke, whatever becomes of it: typing takes the input-language preview down
            if matches!(ty, CGEventType::KeyDown) { seen_input(st); let a = st.app.engine.on_keystroke(Instant::now()); run_actions(st, a); }
            let target = e.get_integer_value_field(EventField::EVENT_TARGET_UNIX_PROCESS_ID as CGEventField);
            let Some(pid) = key_pid(target, || frontmost().map(|(pid, _, _)| pid)) else {
                // Never borrow the previous app's context for an unidentified key.
                missed_input(st);
                return false
            };
            if typing_in_our_window(st, pid) { return false }
            let code = e.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE) as u16;
            let key = if matches!(ty, CGEventType::KeyUp) {
                // the only release that matters: Tab, while it is held over the bubble
                if code != 0x30 || !st.app.engine.is_bubble_key(&Key::TabUp) { return false }
                seen_input(st);
                Key::TabUp
            } else { let Some(key) = translate(code, e.get_flags().bits()) else { return false }; key };
            if pid != st.last_pid { let (id, name) = app_of(pid); front_changed(st, pid, &id, &name); arm_focus_look(st, false); }
            // typeThai is off in this app: every key reaches it untouched, before any AX work
            if st.app.engine.app_off() { return false }
            // these may move focus inside the app: a closed gate re-checks, and so does the preview's policy (a look
            // armed by a key never pins the preview: the caret under it is not laid out yet, and Enter/⌘C are typing)
            if matches!(key, Key::Tab | Key::TabBack | Key::Esc | Key::Nav | Key::PickRow(_) | Key::Boundary(Boundary::Enter)) { touch(st); arm_focus_look(st, true); }
            let thai = bridge::INPUT_THAI.load(Ordering::SeqCst);
            st.app.engine.set_thai_active(thai);
            // A frame arriving during the focus check was still unseen when
            // this key arrived. Only the capture loop can replace the offer.
            let presented = st.bubble.presented();
            let control = matches!(key, Key::Hotkey(_)) || st.app.engine.is_bubble_key(&key) || st.app.engine.rolls_tab(&key);
            let first = matches!(key, Key::Char(_)) && st.app.engine.buffer().is_empty() && !control;
            let boundary = matches!(key, Key::Boundary(_) | Key::Tab);
            let secure = unsafe { IsSecureEventInputEnabled() };
            if !matches!(key, Key::Hotkey(Hotkey::TogglePause)) {
                if secure || (!control && thai && st.app.engine.rev.is_none()) {
                    let a = if secure { st.app.engine.on_focus(false) } else { st.app.engine.reset() }; run_actions(st, a); return false
                }
                field_collect(st);
                let open = st.gate.open(false, || false);
                // Tab over rows arms a chord. The release can commit it. Check
                // the destination at commit time, including Space over a live row.
                let ask = if control {
                    !matches!(key, Key::Tab | Key::SelectPrev | Key::SelectNext | Key::Hotkey(Hotkey::Dismiss))
                } else { st.gate.must_ask(first || boundary, open) };
                if ask {
                    if !check_key(st, pid, first) { let a = st.app.engine.on_focus(false); run_actions(st, a); return false }
                    // Typing can beat a pending preview. Keep the idle policy
                    // current without letting a late click reply re-pin it.
                    if first {
                        let _ = st.app.engine.set_field(true);
                        let a = st.app.engine.on_keystroke(Instant::now()); run_actions(st, a);
                        st.badge_due = None;
                    }
                } else if !control {
                    if st.gate.refresh_due(Instant::now(), true) { field_refresh(st); }
                    if !open { let a = st.app.engine.reset(); run_actions(st, a); return false }
                }
            }
            st.app.engine.auto_safe = st.gate.text() && !secure;
            let was = st.app.engine.paused; let o = st.app.engine.on_mac_key(key, presented);
            if was != st.app.engine.paused { send(UiMsg::Paused(st.app.engine.paused)) }
            run_actions(st, o.actions); st.app.maybe_save();
            // caret moves with every keystroke: follow it while the bubble is up (after the app handled the key)
            if st.app.engine.bubble_visible() { arm_caret_follow(st); }
            o.swallow
        }
        _ => false,
    }).unwrap_or(false);
    if r { CallbackResult::Drop } else { CallbackResult::Keep }
}

/// The tap's port, for switching it back on from the callback without the state (`on_event`). Null while there is none.
static TAP_PORT: std::sync::atomic::AtomicPtr<c_void> = std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());
/// macOS switched the tap off (`on_event` has switched it back on): its callback overran (a loaded machine, an app
/// slow to answer Accessibility) or user input did. Keys typed until now went to the app unseen — an Enter, a click
/// elsewhere — so what is on screen may be about text that is gone: forget the word and the focus verdict, and take
/// the bubble and the preview down. The look that follows tells the preview whether focus is still in a text field.
fn tap_disabled(st: &mut State, timeout: bool) {
    eprintln!("typeThai: macOS switched the event tap off ({}); back on, and the keys typed meanwhile were not seen", if timeout { "too slow" } else { "user input" });
    missed_input(st);
}
fn missed_input(st: &mut State) {
    st.gate.reset(); st.field_rx = None; seen_input(st);
    let a = st.app.engine.keys_missed(); run_actions(st, a);
    arm_focus_look(st, true);
}
/// Keys (or the workspace) moved to another app: its delete unit, a fresh gate, and nothing left on screen from the
/// last one. The tray's app item follows, and turning typeThai off there takes anything on screen down.
fn front_changed(st: &mut State, pid: i64, id: &str, name: &str) {
    cancel_pause(st);
    st.last_pid = pid; st.app.engine.delete_unit = DeleteUnit::of_app(id); st.gate.reset(); st.field_rx = None; st.watch_rx = None; st.preview = None; arm_caret_follow(st);
    let mut a = if id.is_empty() { vec![] } else { st.app.set_front_app(id, if name.is_empty() { id } else { name }) };
    // the new app's caret is somewhere else, and the pill may be up over the old one
    a.extend(st.app.engine.reset()); run_actions(st, a);
}
/// A key or a click: the bubble's focus watch waits again, and a look it has in flight is stale.
fn seen_input(st: &mut State) { cancel_pause(st); st.watch.input(Instant::now()); st.watch_rx = None; st.preview = None; }
/// The bubble is up and the user has been quiet (`field::Watch`): look at focus off the tap thread, and take the bubble
/// down once focus is no longer in a text field (an unknown one keeps it, by the gate's rule).
fn watch_bubble(st: &mut State, now: Instant) {
    if let Some(rx) = st.watch_rx.take() {
        match rx.try_recv() {
            Ok(f) => { st.watch.answered(now); if !field::Gate::told(f).open(false, || false) { let a = st.app.engine.on_focus(false); run_actions(st, a); } }
            Err(std::sync::mpsc::TryRecvError::Empty) => { st.watch_rx = Some(rx); return }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => st.watch.answered(now),
        }
    }
    if st.watch.due(now, st.app.engine.bubble_visible()) {
        st.watch_rx = background_field(st);
        if st.watch_rx.is_none() { st.watch.answered(now) }
    }
}
fn typing_in_our_window(st: &mut State, target_pid: i64) -> bool {
    let us = std::process::id() as i64;
    if target_pid != us { return false }
    if st.last_pid != us {
        st.last_pid = us;
        // the Settings window has focus: no caret of ours to sit over, and the preview belongs to the app behind it
        send(UiMsg::HideBadge);
        let a = st.app.engine.reset();
        run_actions(st, a);
    }
    true
}
/// The input source now in effect, as the menu bar shows it.
fn source_lang() -> InputLang { if bridge::INPUT_THAI.load(Ordering::SeqCst) { InputLang::Thai } else { InputLang::Latin } }
/// Focus may have moved into or out of a text field (a click, an app switch, a focus key): `focus_look` asks AX once the
/// app has settled. The handler that saw the trigger cannot wait for it. `key`: a keystroke armed it, so this is not a
/// focus the user made (see `Engine::set_field`), and nothing is shown on the spot.
fn arm_focus_look(st: &mut State, key: bool) { st.badge_due = Some((Instant::now() + field::SETTLE, key)); }
/// One fresh look at Focus, then the preview's policy: a focus the user made (a click, an app switch) shows the preview
/// and keeps it up while nothing has been typed in that field; elsewhere, or in a password field, it goes. The verdict
/// is the gate's own rule (macOS has no caret flag: the focused element decides, and an unknown one opens).
fn focus_look(st: &mut State, key: bool) {
    // a click, Cmd+Tab or the workspace may have brought another app forward: the tray names it, its off state may
    // differ, and nothing of the last app's stays up
    if let Some((pid, bundle, name)) = frontmost() {
        // our own Settings window: no caret of ours to sit over, and no AX look at ourselves from this thread
        if pid as i64 == std::process::id() as i64 { let a = st.app.engine.on_focus(false); run_actions(st, a); return }
        if pid as i64 != st.last_pid { front_changed(st, pid as i64, &bundle, &name); }
    }
    preview::request(st, preview::Request::Look { key });
}
fn service_settings(st: &mut State) {
    let cmds = bridge::take_settings();
    if cmds.is_empty() && !bridge::take(&bridge::REQ_SETTINGS) { return }
    let (snap, hide) = crate::prefs::apply_commands(&mut st.app, cmds);
    run_actions(st, hide);
    send(UiMsg::Settings(snap));
}
const TICK: Duration = Duration::from_millis(25);

fn cancel_pause(st: &mut State) {
    if let Some(t) = st.pause.take() {
        unsafe { core_foundation::runloop::CFRunLoopTimerInvalidate(t.as_concrete_TypeRef()); }
    }
    st.bubble.cancel_prepare();
}

// Only the final tick before a qualifying pause needs a one-shot. Continuous
// fast input never queues a timer per character or waits for a position.
fn schedule_pause(st: &mut State, now: Instant) {
    let Some(deadline) = st.app.engine.pause_deadline() else { return };
    if st.pause.is_some() || deadline > now + TICK { return }
    st.bubble.prepare();
    let fire = core_foundation::date::CFDate::now().abs_time() + deadline.saturating_duration_since(Instant::now()).as_secs_f64();
    let timer = CFRunLoopTimer::new(fire, 0., 0, 0, pause_cb, std::ptr::null_mut());
    CFRunLoop::get_current().add_timer(&timer, unsafe { kCFRunLoopCommonModes });
    st.pause = Some(timer);
}

extern "C" fn pause_cb(timer: CFRunLoopTimerRef, _: *mut c_void) {
    with(|st| {
        if !st.pause.as_ref().is_some_and(|t| t.as_concrete_TypeRef() == timer) { return }
        st.pause = None;
        let now = Instant::now();
        if st.app.engine.pause_deadline().is_some_and(|t| t <= now) {
            idle(st, now);
        }
    });
}

fn poll_bubble(st: &mut State) {
    if !bridge::FRONT_CHANGED.load(Ordering::SeqCst) && st.app.engine.bubble_visible() && !unsafe { IsSecureEventInputEnabled() } {
        st.bubble.poll();
    }
}

fn idle(st: &mut State, now: Instant) {
    if bridge::FRONT_CHANGED.load(Ordering::SeqCst) { return }
    if unsafe { IsSecureEventInputEnabled() } {
        cancel_pause(st);
        let a = st.app.engine.on_focus(false); run_actions(st, a);
        return
    }
    let a = st.app.engine.on_idle(now); run_actions(st, a);
}

extern "C" fn timer_cb(_t: CFRunLoopTimerRef, _i: *mut c_void) {
    with(|st| {
        service_settings(st);
        while let Some(r) = st.worker.poll() { let a = st.app.engine.on_reply(r); run_actions(st, a); }
        if bridge::take(&bridge::REQ_TOGGLE_PAUSE) { let o = st.app.engine.on_key(Key::Hotkey(Hotkey::TogglePause)); run_actions(st, o.actions); send(UiMsg::Paused(st.app.engine.paused)); }
        let now = std::time::Instant::now();
        // refused earlier: try once a second, so a grant takes effect without a relaunch
        if st.tap_port.is_null() && st.tap_try.is_none_or(|t| now.duration_since(t) >= std::time::Duration::from_millis(1000)) {
            st.tap_try = Some(now);
            if arm_tap(st) { eprintln!("typeThai: event tap created"); send(UiMsg::Permission(false)) }
        }
        idle(st, now);
        schedule_pause(st, now);
        if st.gate.refresh_due(now, false) { field_refresh(st); }
        // another app came to the front without a key or a click the tap saw (a gesture, an app activating itself):
        // the bubble goes now, and the look after it settles decides the preview
        if bridge::take(&bridge::FRONT_CHANGED) {
            if let Some((pid, bundle, name)) = frontmost().filter(|(pid, _, _)| *pid as i64 != st.last_pid) {
                if pid as i64 == std::process::id() as i64 { st.last_pid = pid as i64; let a = st.app.engine.on_focus(false); run_actions(st, a); } else { front_changed(st, pid as i64, &bundle, &name); }
                arm_focus_look(st, false);
            }
        }
        if let Some((_, key)) = st.badge_due.filter(|(t, _)| now >= *t) { st.badge_due = None; focus_look(st, key); }
        preview::poll(st);
        watch_bubble(st, now);
        if bridge::REQ_BADGE.lock().unwrap().take().is_some() { preview::request(st, preview::Request::Badge { pin: false }); }
        // the caret under a bubble or preview that is up follows the app's own: the first read after a key is often
        // still the pre-keystroke one, and an app that scrolls (a terminal) moves it while the pill shows
        poll_bubble(st);
        if st.follow.take(now, st.app.engine.bubble_visible() || st.app.engine.badge_shown()) {
            if st.app.engine.bubble_visible() { st.bubble.refresh() } else { preview::request(st, preview::Request::Move) }
        }
        if bridge::take(&bridge::REQ_QUIT) { st.app.save_and_wait(); send(UiMsg::Stopped); CFRunLoop::get_current().stop(); }
    });
}

/// Capture thread: owns the Engine, the CGEventTap and its own CFRunLoop; talks to the gpui UI only via `tx`/statics.
/// `TYPETHAI_FAKE_UNTRUSTED=1`: behave as if macOS refused the tap, so the permission path can be walked by hand.
fn no_permission() -> bool { std::env::var_os("TYPETHAI_FAKE_UNTRUSTED").is_some() }

/// Make the event tap on this thread and arm it. False while macOS refuses one (no Accessibility for this build, or a
/// record saved by an older copy answering for us): the app then keeps running without it, says so, and retries, so
/// granting the permission takes effect without a relaunch.
fn arm_tap(st: &mut State) -> bool {
    st.tap = None; st.tap_port = std::ptr::null(); TAP_PORT.store(std::ptr::null_mut(), Ordering::SeqCst);
    if no_permission() { return false }
    let tap = match CGEventTap::new(CGEventTapLocation::Session, CGEventTapPlacement::HeadInsertEventTap, CGEventTapOptions::Default,
        vec![CGEventType::KeyDown, CGEventType::KeyUp, CGEventType::FlagsChanged, CGEventType::LeftMouseDown, CGEventType::RightMouseDown, CGEventType::OtherMouseDown], |_p, ty, e| on_event(ty, e)) {
        Ok(t) => t,
        Err(_) => return false,
    };
    st.tap_port = tap.mach_port().as_concrete_TypeRef() as *const c_void; TAP_PORT.store(st.tap_port as *mut c_void, Ordering::SeqCst);
    let src = tap.mach_port().create_runloop_source(0).expect("runloop source");
    CFRunLoop::get_current().add_source(&src, unsafe { kCFRunLoopCommonModes });
    tap.enable();
    st.tap = Some(tap);
    true
}

/// The bundle id macOS judges this process by. None for an unbundled build (a dev binary started from a terminal): its
/// permissions are the app's that started it, so it can neither read nor repair its own record.
fn bundle_id() -> Option<String> { std::env::var("__CFBundleIdentifier").ok().filter(|s| !s.is_empty()) }

/// Forget this app's own Accessibility record, once per version, and ask for it again. A record saved by an older copy
/// (signed ad-hoc, or by the pre-0.5 certificate) keeps answering for the build in front of the user: the switch looks
/// on and nothing works, and every launch asks again. Only this app's identifier is touched, and only when the app is
/// the installed bundle (`tccutil` would otherwise clear the installed copy's record for a dev build's sake, which is
/// also why the marker lives beside the state file).
fn repair_permission_once(state: &std::path::Path, id: &str, version: &str) {
    let marker = state.with_file_name("permission-repair");
    if std::fs::read_to_string(&marker).is_ok_and(|seen| seen.trim() == version) { return }
    eprintln!("typeThai: no event tap; clearing {id}'s own Accessibility record so it can be granted again");
    let _ = std::process::Command::new("/usr/bin/tccutil").args(["reset", "Accessibility", id]).status();
    if let Some(dir) = marker.parent() { let _ = std::fs::create_dir_all(dir); }
    let _ = std::fs::write(&marker, version);
}

fn capture_thread(app: App, tx: Sender<UiMsg>) {
    TX.with(|t| *t.borrow_mut() = Some(tx.clone()));
    ST.with(|s| *s.borrow_mut() = Some(State { app, worker: rewrite::Worker::spawn(|| MacHost), last_pid: -1, tap_port: std::ptr::null(), tap: None, tap_try: None, follow: follow::Follow::default(), bubble: bubble::Bubble::start(), pause: None, keys: focus::Keys::start(), preview: None, gate: field::Gate::default(), ax: ax_worker(), field_rx: None, watch: field::Watch::default(), watch_rx: None, badge_due: Some((std::time::Instant::now(), false)) }));
    let armed = with(|st| arm_tap(st)).unwrap_or(false);
    if !armed {
        eprintln!("typeThai: no event tap yet; running without it and trying again once Accessibility is granted");
        let _ = tx.send(UiMsg::Permission(true));
    }
    let timer = CFRunLoopTimer::new(core_foundation::date::CFDate::now().abs_time() + 0.2, TICK.as_secs_f64(), 0, 0, timer_cb, std::ptr::null_mut());
    CFRunLoop::get_current().add_timer(&timer, unsafe { kCFRunLoopCommonModes });
    CFRunLoop::run_current();
}

/// Ask macOS for Accessibility, showing its prompt once per process.
pub fn request_permission() {
    unsafe {
        let opts = CFDictionary::from_CFType_pairs(&[(CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt), CFBoolean::true_value().as_CFType())]);
        AXIsProcessTrustedWithOptions(opts.as_concrete_TypeRef());
    }
    let _ = std::process::Command::new("/usr/bin/open").arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility").status();
}

/// Wake from sleep: the machine may have been away for days, so the update check gets a nudge (`update::check_on_wake`,
/// which throttles itself). The observation is never removed — it lasts as long as the process — so the token the
/// center hands back is not kept.
pub fn watch_wake() {
    use objc2_app_kit::{NSWorkspace, NSWorkspaceDidWakeNotification};
    use objc2_foundation::NSNotification;
    use std::ptr::NonNull;
    let center = NSWorkspace::sharedWorkspace().notificationCenter();
    let block = block2::RcBlock::new(|_: NonNull<NSNotification>| crate::update::check_on_wake());
    let _ = unsafe { center.addObserverForName_object_queue_usingBlock(Some(NSWorkspaceDidWakeNotification), None, None, &block) };
}

/// Another app came to the front (`bridge::FRONT_CHANGED`, picked up by the capture thread's timer). Delivered on the
/// main thread, which owns the shared workspace; observed for as long as the process runs, so the token is not kept.
pub fn watch_front_app() {
    use objc2_app_kit::{NSWorkspace, NSWorkspaceDidActivateApplicationNotification};
    use objc2_foundation::NSNotification;
    use std::ptr::NonNull;
    let center = NSWorkspace::sharedWorkspace().notificationCenter();
    let block = block2::RcBlock::new(|_: NonNull<NSNotification>| bridge::FRONT_CHANGED.store(true, Ordering::SeqCst));
    let _ = unsafe { center.addObserverForName_object_queue_usingBlock(Some(NSWorkspaceDidActivateApplicationNotification), None, None, &block) };
}

pub fn run(app: App) {
    if unsafe { !AXIsProcessTrusted() } && !no_permission() {
        // a record that does not match this build is the reported "the switch is on and nothing works": clear our own
        // once per version, then ask again. The capture thread keeps retrying, so no relaunch is needed afterwards.
        if let Some(id) = bundle_id() { repair_permission_once(&app.state_path, &id, env!("CARGO_PKG_VERSION")) }
        request_permission();
        eprintln!("typeThai needs Accessibility permission: System Settings > Privacy & Security > Accessibility.");
    }
    sync_input_source();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new().name("typethai-capture".into()).spawn(move || capture_thread(app, tx)).expect("capture thread");
    crate::ui::run(rx); // gpui owns the main thread / NSApplication run loop
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{bare_engine_for_test, CompleteMode, TabKey};
    use typethai_core::completer::Completer;

    #[test]
    fn a_key_uses_its_own_target_or_the_current_front_app() {
        assert_eq!(key_pid(17, || panic!("unnecessary workspace lookup")), Some(17));
        assert_eq!(key_pid(0, || Some(17)), Some(17));
        assert_eq!(key_pid(-1, || Some(18)), Some(18));
        assert_eq!(key_pid(0, || None), None);
        assert_eq!(key_pid(0, || Some(-1)), None);
    }

    #[test]
    fn a_missing_target_does_not_cancel_tab_at_the_settled_focus_look() {
        // Before the fix the tap stored zero. On the first tick at or after
        // SETTLE, focus_look saw 17 != 0 and front_changed cleared the chord.
        for (down, up) in [(0, 0), (0, 17), (17, 0), (17, 17)] {
            for ms in [40, 55, 90, 120, 180] {
                let mut e = bare_engine_for_test();
                e.opts.tab_key = TabKey::Cycle;
                e.opts.complete = CompleteMode::Pause;
                e.opts.tab_hold = Duration::from_millis(200);
                e.en_comp = Some(Completer::new([("help".into(), 30.)]));
                e.on_key(Key::Char('h'));
                e.on_idle(e.pause_deadline().unwrap());
                assert!(e.bubble_visible());

                let front = || Some(17);
                let pid = key_pid(down, front).unwrap();
                let tab = translate(0x30, 0).unwrap();
                let start = Instant::now();
                assert!(e.on_mac_key(tab, true).swallow);
                let mut elapsed = TICK;
                while elapsed <= Duration::from_millis(ms) {
                    e.on_idle(start + elapsed);
                    if elapsed >= field::SETTLE { assert_eq!(pid, i64::from(front().unwrap())); }
                    elapsed += TICK;
                }
                assert_eq!(key_pid(up, front), Some(pid));
                assert!(e.is_bubble_key(&Key::TabUp));
                let release = e.on_mac_key(Key::TabUp, true);
                assert!(release.swallow);
                assert_eq!(release.actions.iter().filter(|a| matches!(a, Action::Replace { .. })).count(), 1);
                assert!(release.actions.contains(&Action::Replace { delete: 0, insert: "elp".into(), then: None }));
                assert!(e.bubble_visible());
                // The active cycle still routes releases. A second one must not edit again.
                let extra = e.on_mac_key(Key::TabUp, true);
                assert!(!extra.swallow && extra.actions.is_empty());
            }
        }
    }
}
