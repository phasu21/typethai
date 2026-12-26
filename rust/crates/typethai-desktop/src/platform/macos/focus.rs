//! A fresh query per checked key. The tap waits only for its own reply, never a
//! preview or an earlier key. The worker keeps an element for identity comparison,
//! not a security or writability verdict.
use super::*;
use core_foundation::array::CFArray;
use std::sync::mpsc::{self, SyncSender};
use std::time::Duration;

const BUDGET: Duration = Duration::from_millis(50);
type Reply = Option<(Field, bool)>; // None: protected or failed, bool: element changed
pub(super) struct Keys {
    requests: SyncSender<(i64, Sender<Reply>)>,
    expired: Option<Receiver<Reply>>,
}

impl Keys {
    pub(super) fn start() -> Self {
        let (tx, rx) = mpsc::sync_channel::<(i64, Sender<Reply>)>(1);
        std::thread::Builder::new().name("typethai-focus".into()).spawn(move || {
            let mut editor = Editor::new();
            for (pid, reply) in rx {
                let result = check(pid, Some(&mut editor)).ok();
                let _ = reply.send(result);
            }
        }).expect("focus thread");
        Self { requests: tx, expired: None }
    }

    pub(super) fn ask(&mut self, pid: i64) -> Reply {
        // A hung application should cost at most one timeout. Pass later
        // keys through until that request finishes, discarding its result.
        if self.expired.as_ref().is_some_and(|rx| matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty))) { return None }
        self.expired = None;
        let (tx, rx) = mpsc::channel();
        self.requests.try_send((pid, tx)).ok()?;
        match rx.recv_timeout(BUDGET) {
            Ok(answer) => answer,
            Err(_) => { self.expired = Some(rx); None }
        }
    }
}

// Only a retained, type-checked AXUIElement goes to the settable reader. Both
// readers use the immutable proxy for queries only, never to change its timeout.
struct Element(CFType);
unsafe impl Send for Element {}
const RANGE: &str = "AXSelectedTextRange";
const VALUE: &str = "AXValue";
type Probe = (Element, &'static str, Sender<bool>);
struct Editor {
    // The inner None is an observed "no element", also a change of focus.
    previous: Option<Option<CFType>>,
    first: Option<&'static str>,
    requests: SyncSender<Probe>,
}

impl Editor {
    fn new() -> Self {
        let (tx, rx) = mpsc::sync_channel::<Probe>(1);
        std::thread::Builder::new().name("typethai-settable".into()).spawn(move || {
            for (element, name, reply) in rx {
                let _ = reply.send(unsafe { ax_settable(element.0.as_CFTypeRef(), name) });
            }
        }).expect("settable thread");
        Self { previous: None, first: None, requests: tx }
    }

    fn changed(&self, element: &Option<CFType>) -> bool {
        self.previous.as_ref().is_some_and(|last| last != element)
    }

    // Overlap one settable request with the attribute batch and any subrole
    // retry. Even the same element can become read-only or secure between keys.
    fn begin(&mut self, element: &CFType) -> Option<(&'static str, Receiver<bool>)> {
        let name = self.first.take()?;
        let (tx, rx) = mpsc::channel();
        self.requests.try_send((Element(element.clone()), name, tx)).ok()?;
        Some((name, rx))
    }
}

fn writable(first: &'static str, mut test: impl FnMut(&'static str) -> bool) -> Option<&'static str> {
    let other = if first == RANGE { VALUE } else { RANGE };
    [first, other].into_iter().find(|&name| test(name))
}

pub(super) fn background(pid: i64) -> Field {
    check(pid, None).map_or(Field::NotText, |(field, _)| field)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure { CannotComplete, Denied }
use Failure::*;

// None is an inconclusive AX message, never a positive focus verdict. Keys
// reject both errors and the gate and idle watch still treat both as non-text.
pub(super) fn preview_text(pid: i64) -> Option<bool> {
    match check(pid, None) {
        Ok((field, _)) => Some(field != Field::NotText),
        Err(CannotComplete) => None,
        Err(Denied) => Some(false),
    }
}

fn check(expected: i64, mut editor: Option<&mut Editor>) -> Result<(Field, bool), Failure> {
    autoreleasepool(|_| unsafe {
        if IsSecureEventInputEnabled() || !ax_trusted() { return Err(Denied) }
        let (pid, bundle, _) = frontmost().ok_or(Denied)?;
        if (expected > 0 && pid as i64 != expected) || pid == std::process::id() as i32 { return Err(Denied) }
        let fresh = !ENABLED.lock().unwrap().contains(&pid);
        let raw = app_element(pid, &bundle);
        if raw.is_null() { return Err(Denied) }
        let app = CFType::wrap_under_create_rule(raw);
        let app = app.as_CFTypeRef();
        let element = focus_element(app)?;
        let changed = editor.as_ref().is_some_and(|e| e.changed(&element));
        let known = field::known_text_app(&bundle);
        let lazy = lazy_tree(pid);
        let field = if let Some(f) = &element {
            let fe = f.as_CFTypeRef();
            let probe = editor.as_mut().filter(|_| !changed && !known).and_then(|e| e.begin(f));
            let (role, range) = attributes(fe, known)?;
            let set = if !known && range && !field::TEXT_ROLES.contains(&role.as_str()) {
                let mut answer = probe;
                writable(answer.as_ref().map_or(RANGE, |p| p.0), |name| match answer.take() {
                    Some((_, rx)) => rx.recv_timeout(BUDGET).unwrap_or(false),
                    None => ax_settable(fe, name),
                })
            } else { None };
            if let Some(e) = &mut editor { e.first = set; }
            field::ax(Some(&role), range, set.is_some(), true, lazy)
        } else {
            field::ax(None, false, false, attr(app, "AXFocusedWindow")?.is_some(), lazy)
        };
        if IsSecureEventInputEnabled() || frontmost().ok_or(Denied)?.0 != pid { return Err(Denied) }
        if let Some(e) = editor { e.previous = Some(element); }
        let field = if known { Field::Text } else if fresh && lazy && field != Field::Text { Field::Unknown } else { field };
        Ok((field, changed))
    })
}

// A missing optional attribute is normal. A messaging error, invalid element,
// disabled API or bogus success without a value must not have that meaning.
unsafe fn attr(e: AXUIElementRef, name: &str) -> Result<Option<CFType>, Failure> {
    let mut v = std::ptr::null();
    match AXUIElementCopyAttributeValue(e, CFString::new(name).as_concrete_TypeRef(), &mut v) {
        0 if !v.is_null() => Ok(Some(CFType::wrap_under_create_rule(v))),
        -25205 | -25212 => Ok(None), // kAXErrorAttributeUnsupported / kAXErrorNoValue
        -25204 => Err(CannotComplete), // kAXErrorCannotComplete
        _ => Err(Denied),
    }
}

unsafe fn focus_element(app: AXUIElementRef) -> Result<Option<CFType>, Failure> {
    let raw = AXUIElementCreateSystemWide();
    if raw.is_null() { return Err(Denied) }
    let system = CFType::wrap_under_create_rule(raw);
    let f = match attr(system.as_CFTypeRef(), "AXFocusedUIElement")? {
        Some(f) => Some(f),
        None => attr(app, "AXFocusedUIElement")?,
    };
    if let Some(f) = &f {
        if f.type_of() != AXUIElementGetTypeID() { return Err(Denied) }
    }
    Ok(f)
}

unsafe fn attributes(fe: AXUIElementRef, known: bool) -> Result<(String, bool), Failure> {
    let names = CFArray::from_CFTypes(&["AXRole", "AXSubrole", RANGE].map(CFString::new));
    let mut raw = std::ptr::null();
    let ok = AXUIElementCopyMultipleAttributeValues(fe, names.as_concrete_TypeRef(), 0, &mut raw) == 0;
    let values = (ok && !raw.is_null()).then(|| CFArray::wrap_under_create_rule(raw));
    read(values.as_ref(), known, |name| attr(fe, name))
}

fn valid_range(v: &CFType) -> bool {
    let mut range = CFRange { location: 0, length: 0 };
    unsafe {
        v.type_of() == AXValueGetTypeID() && AXValueGetType(v.as_CFTypeRef()) == kAXValueCFRangeType
            && AXValueGetValue(v.as_CFTypeRef(), kAXValueCFRangeType, &mut range as *mut _ as _)
            && range.location >= 0 && range.length >= 0
    }
}

fn read(values: Option<&CFArray<CFType>>, known: bool, mut retry: impl FnMut(&str) -> Result<Option<CFType>, Failure>) -> Result<(String, bool), Failure> {
    let value = |i| values.and_then(|a| a.get(i));
    let string = |v: &CFType| v.downcast::<CFString>().map(|s| s.to_string()).filter(|s| !s.is_empty());
    // A failed subrole retry must not mask an already visible secure role.
    let role = value(0).and_then(|v| string(&v));
    if role.as_deref() == Some("AXSecureTextField") { return Err(Denied) }
    // Even an unsupported slot in a successful batch can resolve to a secure
    // subrole on a direct read. Only an explicit absence is a normal omission.
    let subrole = match value(1).and_then(|v| string(&v)) {
        Some(s) => Some(s),
        None => match retry("AXSubrole")? {
            Some(v) => Some(string(&v).ok_or(Denied)?),
            None => None,
        },
    };
    if subrole.as_deref() == Some("AXSecureTextField") { return Err(Denied) }
    if known && role.is_none() { return Ok((String::new(), false)) }
    let role = match role {
        Some(s) => s,
        None => {
            let s = string(&retry("AXRole")?.ok_or(Denied)?).ok_or(Denied)?;
            if s == "AXSecureTextField" { return Err(Denied) }
            s
        }
    };
    if known { return Ok((role, false)) }
    let range = !field::TEXT_ROLES.contains(&role.as_str()) &&
        (value(2).is_some_and(|v| valid_range(&v)) || retry(RANGE)?.is_some_and(|v| valid_range(&v)));
    Ok((role, range))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string(s: &str) -> CFType { CFString::new(s).into_CFType() }
    fn value<T>(kind: u32, v: T) -> CFType {
        unsafe { CFType::wrap_under_create_rule(AXValueCreate(kind, &v as *const T as _)) }
    }
    fn range() -> CFType { value(kAXValueCFRangeType, CFRange { location: 3, length: 0 }) }
    fn error() -> CFType { value(5, -25205i32) } // kAXErrorAttributeUnsupported

    #[test]
    fn batch_is_sufficient_and_secure_wins_even_for_known_apps() {
        let ordinary = CFArray::from_CFTypes(&[string("AXTextArea"), string("AXStandard"), range()]);
        assert_eq!(read(Some(&ordinary), false, |_| panic!()), Ok(("AXTextArea".into(), true)));
        let secure = CFArray::from_CFTypes(&[string("AXTextField"), string("AXSecureTextField"), range()]);
        for known in [false, true] {
            assert_eq!(read(Some(&secure), known, |_| panic!()), Err(Denied));
        }
    }

    #[test]
    fn retry_subrole_first_even_if_batch_says_unsupported_or_is_truncated() {
        let batch = CFArray::from_CFTypes(&[string("AXTextArea"), error(), error()]);
        let short = CFArray::from_CFTypes(&[string("AXTextArea")]);
        for values in [Some(&batch), Some(&short), None] {
            for retry in [Ok(Some(string("AXSecureTextField"))), Ok(Some(error())), Err(Denied)] {
                assert_eq!(read(values, false, |name| {
                    assert_eq!(name, "AXSubrole");
                    retry.clone()
                }), Err(Denied));
            }
        }
    }

    #[test]
    fn a_messaging_failure_cannot_mask_an_explicit_secure_role() {
        let ordinary = CFArray::from_CFTypes(&[string("AXTextField"), error()]);
        let secure = CFArray::from_CFTypes(&[string("AXSecureTextField"), error()]);
        for known in [false, true] {
            assert_eq!(read(Some(&ordinary), known, |_| Err(CannotComplete)), Err(CannotComplete));
            assert_eq!(read(Some(&secure), known, |_| Err(CannotComplete)), Err(Denied));
        }
    }

    #[test]
    fn ordinary_missing_subrole_and_bad_ranges_are_distinct() {
        let batch = CFArray::from_CFTypes(&[string("AXTextArea"), error(), range()]);
        assert_eq!(read(Some(&batch), false, |name| {
            assert_eq!(name, "AXSubrole");
            Ok(None)
        }), Ok(("AXTextArea".into(), true)));
        for bad in [error(), string("bad"), value(kAXValueCFRangeType, CFRange { location: -1, length: 0 })] {
            let batch = CFArray::from_CFTypes(&[string("AXTextArea"), string("AXStandard"), bad.clone()]);
            assert_eq!(read(Some(&batch), false, |name| {
                assert_eq!(name, RANGE);
                Ok(Some(bad.clone()))
            }), Ok(("AXTextArea".into(), false)));
        }
        let combo = CFArray::from_CFTypes(&[string("AXComboBox"), string("AXStandard"), error()]);
        assert_eq!(read(Some(&combo), false, |_| panic!()), Ok(("AXComboBox".into(), false)));
    }

    #[test]
    fn settable_hint_changes_order_only_and_read_only_stays_closed() {
        let mut calls = vec![];
        let hint = writable(RANGE, |name| { calls.push(name); name == VALUE }).unwrap();
        assert_eq!(calls, [RANGE, VALUE]);
        calls.clear();
        assert_eq!(writable(hint, |name| { calls.push(name); true }), Some(VALUE));
        assert_eq!(calls, [VALUE]);
        calls.clear();
        assert_eq!(writable(hint, |name| { calls.push(name); false }), None);
        assert_eq!(calls, [VALUE, RANGE]);
    }

    #[test]
    fn a_repeat_editor_overlaps_one_fresh_probe_and_tracks_silent_focus_changes() {
        let (requests, rx) = mpsc::sync_channel(1);
        let field = string("editor");
        let mut editor = Editor { requests, previous: Some(Some(field.clone())), first: Some(VALUE) };
        assert!(!editor.changed(&Some(string("editor"))));
        assert!(editor.changed(&Some(string("other"))));
        assert!(editor.changed(&None));
        let (name, answer) = editor.begin(&field).unwrap();
        assert_eq!(name, VALUE);
        let (_, attr, tx) = rx.try_recv().expect("probe must start before the batch");
        assert_eq!(attr, VALUE);
        assert!(editor.begin(&field).is_none());
        tx.send(false).unwrap();
        assert!(!answer.try_recv().unwrap());
        editor.previous = Some(None);
        assert!(editor.changed(&Some(field)));
    }

    #[test]
    fn a_stalled_check_cannot_queue_more_checks_or_approve_another_key() {
        let (requests, rx) = mpsc::sync_channel(1);
        let mut keys = Keys { requests, expired: None };
        assert_eq!(keys.ask(1), None);
        let (_, old) = rx.try_recv().unwrap();
        assert_eq!(keys.ask(1), None);
        assert!(rx.try_recv().is_err());
        old.send(Some((Field::Text, false))).unwrap();
        let worker = std::thread::spawn(move || {
            let (pid, reply) = rx.recv().unwrap();
            assert_eq!(pid, 2);
            reply.send(None).unwrap();
        });
        assert_eq!(keys.ask(2), None);
        worker.join().unwrap();
    }
}
