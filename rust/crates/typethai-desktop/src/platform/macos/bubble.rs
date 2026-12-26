//! The tap decides keys and edits immediately. Only placement waits for the focused app.
//! Keep one read in flight, and at most one more due, even while AX is stalled.
use super::{send, Anchor, UiMsg, CFRunLoop, TCFType, kCFRunLoopCommonModes};
use core_foundation::runloop::{CFRunLoopRef, CFRunLoopWakeUp};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError, TrySendError};

extern "C" {
    fn CFRunLoopPerformBlock(rl: CFRunLoopRef, mode: super::CFTypeRef, block: &block2::Block<dyn Fn()>);
}

// Wake the owning loop as soon as AX answers. Only that loop may consume
// a reply or decide which rows it belongs to. Its timer remains a fallback.
fn wake(tap: &CFRunLoop) {
    let block = block2::RcBlock::new(|| { super::with(super::poll_bubble); });
    unsafe {
        CFRunLoopPerformBlock(tap.as_concrete_TypeRef(), kCFRunLoopCommonModes.cast(), &block);
        CFRunLoopWakeUp(tap.as_concrete_TypeRef());
    }
}

pub(super) struct Bubble {
    requests: SyncSender<Sender<Anchor>>,
    reply: Option<Receiver<Anchor>>,
    due: bool,
    anchor: Option<Anchor>,
    ready: Option<Arc<AtomicBool>>,
    // Until the first position arrives: the latest Show, then its selection and hints.
    pending: Vec<UiMsg>,
}

impl Bubble {
    pub(super) fn start() -> Self {
        let (requests, rx) = mpsc::sync_channel::<Sender<Anchor>>(1);
        let tap = CFRunLoop::get_current();
        std::thread::Builder::new().name("typethai-caret".into()).spawn(move || {
            for reply in rx {
                let at = objc2::rc::autoreleasepool(|_| super::caret_anchor().0);
                if reply.send(at).is_ok() { wake(&tap); }
            }
        }).expect("caret thread");
        Self::new(requests)
    }

    fn new(requests: SyncSender<Sender<Anchor>>) -> Self {
        Self { requests, reply: None, due: false, anchor: None, ready: None, pending: vec![] }
    }

    pub(super) fn presented(&self) -> bool {
        self.ready.as_ref().is_some_and(|r| r.load(Ordering::Acquire))
    }

    // Overlap the last part of a pause with one position read. Until Show
    // consumes it, this is only a receiver, never a Move or a cached anchor.
    pub(super) fn prepare(&mut self) {
        if self.ready.is_none() && self.reply.is_none() {
            let (tx, rx) = mpsc::channel();
            if self.requests.try_send(tx).is_ok() { self.reply = Some(rx); }
        }
    }

    pub(super) fn cancel_prepare(&mut self) {
        if self.ready.is_none() { self.reply = None; }
    }

    pub(super) fn refresh(&mut self) {
        self.due = true;
        if self.reply.is_some() { return }
        let (tx, rx) = mpsc::channel();
        match self.requests.try_send(tx) {
            Ok(()) => self.reply = Some(rx),
            // A previous bubble was dismissed before the worker picked up its request. Retry next tick.
            Err(TrySendError::Full(_)) => return,
            Err(TrySendError::Disconnected(_)) => self.place(Anchor { mouse: super::mouse_location(), ..Anchor::default() }),
        }
        self.due = false;
    }

    pub(super) fn poll(&mut self) {
        if self.ready.is_none() { return }
        if let Some(rx) = &self.reply {
            let at = match rx.try_recv() {
                Ok(at) => at,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Anchor { mouse: super::mouse_location(), ..Anchor::default() },
            };
            self.reply = None;
            self.place(at);
        }
        if self.due { self.refresh() }
    }

    fn place(&mut self, at: Anchor) {
        let at = crate::placement::keep_caret(self.anchor.as_ref(), at);
        self.anchor = Some(at);
        if self.pending.is_empty() {
            send(UiMsg::Move(at));
        } else {
            for mut msg in self.pending.drain(..) {
                if let UiMsg::Show { anchor, .. } = &mut msg { *anchor = at }
                send(msg);
            }
        }
    }

    pub(super) fn update(&mut self, mut msg: UiMsg) {
        match &mut msg {
            UiMsg::Hide => {
                // Dropping this receiver also invalidates a late result after a hide and re-show.
                self.reply = None;
                self.due = false;
                self.anchor = None;
                self.ready = None;
                self.pending.clear();
            }
            UiMsg::Show { anchor, ready, .. } => {
                let prepared = self.ready.is_none() && self.reply.is_some();
                self.ready = Some(ready.clone());
                if let Some(at) = self.anchor {
                    *anchor = at;
                    send(msg);
                } else {
                    // Show resets selection, focus, space and cycle in the view, but not a held Tab.
                    self.pending.retain(|m| matches!(m, UiMsg::Hold { .. }));
                    self.pending.insert(0, msg);
                }
                if prepared { self.poll() } else { self.refresh() }
                return
            }
            _ if !self.pending.is_empty() => {
                self.pending.retain(|m| std::mem::discriminant(m) != std::mem::discriminant(&msg));
                // Release any indicator already showing in the badge window immediately.
                if !matches!(msg, UiMsg::Hold { hold: None, .. }) {
                    self.pending.push(msg);
                    return
                }
            }
            _ => {}
        }
        send(msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{bridge::Opt, engine::{Hold, Rail}};

    fn fixture() -> (Bubble, Receiver<Sender<Anchor>>, Receiver<UiMsg>) {
        let (tx, ui) = mpsc::channel();
        super::super::TX.with(|t| *t.borrow_mut() = Some(tx));
        let (tx, reads) = mpsc::sync_channel(1);
        (Bubble::new(tx), reads, ui)
    }

    fn rows(label: &str) -> UiMsg {
        let item = Opt { label: label.into(), reason: None, rated: false };
        UiMsg::Show { items: vec![item], layout: Default::default(), anchor: Anchor::default(), ready: Default::default() }
    }

    fn at(x: f64) -> Anchor {
        Anchor { caret: Some(crate::placement::Rect::new(x, 30., 1., 16.)), ..Anchor::default() }
    }

    #[test]
    fn a_slow_read_keeps_only_the_latest_rows_and_their_controls() {
        let (mut b, reads, ui) = fixture();
        b.update(rows("old"));
        let first = reads.try_recv().unwrap();
        b.update(UiMsg::Select(2));
        b.update(UiMsg::SpaceKey(true));
        for _ in 0..100 { b.update(rows("ใหม่")); b.poll(); }
        b.update(UiMsg::Select(1));
        b.update(UiMsg::Select(0));
        b.update(UiMsg::Focus(Rail::Tab));
        b.update(UiMsg::Cycle(Some((0, 3))));
        assert!(reads.try_recv().is_err() && ui.try_recv().is_err());
        first.send(at(10.)).unwrap();
        b.poll();
        assert!(matches!(ui.try_recv(), Ok(UiMsg::Show { items, anchor, .. }) if items[0].label == "ใหม่" && anchor == at(10.)));
        assert!(matches!(ui.try_recv(), Ok(UiMsg::Select(0))));
        assert!(matches!(ui.try_recv(), Ok(UiMsg::Focus(Rail::Tab))));
        assert!(matches!(ui.try_recv(), Ok(UiMsg::Cycle(Some((0, 3))))));
        assert!(ui.try_recv().is_err());

        // Once visible, rows change immediately. The coalesced follow only moves them.
        let next = reads.try_recv().unwrap();
        b.update(rows("now"));
        assert!(matches!(ui.try_recv(), Ok(UiMsg::Show { items, anchor, .. }) if items[0].label == "now" && anchor == at(10.)));
        next.send(at(20.)).unwrap();
        b.poll();
        assert!(matches!(ui.try_recv(), Ok(UiMsg::Move(a)) if a == at(20.)));
    }

    #[test]
    fn hide_invalidates_a_read_even_if_another_bubble_opens_before_it_finishes() {
        let (mut b, reads, ui) = fixture();
        b.update(rows("first"));
        b.update(UiMsg::Hide);
        b.update(rows("second")); // worker queue still full
        assert!(matches!(ui.try_recv(), Ok(UiMsg::Hide)));
        assert!(reads.try_recv().unwrap().send(at(10.)).is_err());
        b.poll();
        assert!(ui.try_recv().is_err());
        reads.try_recv().unwrap().send(at(20.)).unwrap();
        b.poll();
        assert!(matches!(ui.try_recv(), Ok(UiMsg::Show { items, anchor, .. }) if items[0].label == "second" && anchor == at(20.)));
        b.refresh();
        reads.try_recv().unwrap().send(at(30.)).unwrap();
        b.update(UiMsg::Hide);
        b.poll();
        assert!(matches!(ui.try_recv(), Ok(UiMsg::Hide)));
        assert!(ui.try_recv().is_err());
    }

    #[test]
    fn tab_release_before_placement_never_revives_the_hold() {
        let (mut b, reads, ui) = fixture();
        let now = std::time::Instant::now();
        b.update(rows("one"));
        b.update(UiMsg::Hold { hold: Some(Hold { from: now, full: now }), anchor: None });
        b.update(rows("two"));
        b.update(UiMsg::Hold { hold: None, anchor: None });
        assert!(matches!(ui.try_recv(), Ok(UiMsg::Hold { hold: None, .. })));
        reads.try_recv().unwrap().send(at(10.)).unwrap();
        b.poll();
        assert!(matches!(ui.try_recv(), Ok(UiMsg::Show { .. })));
        assert!(ui.try_recv().is_err());
    }
    #[test]
    fn prepared_caret_publishes_only_at_the_pause_and_only_for_this_input() {
        let (mut b, reads, ui) = fixture();
        b.prepare();
        let stale = reads.try_recv().unwrap();
        b.cancel_prepare();
        assert!(stale.send(at(10.)).is_err());
        b.prepare();
        reads.try_recv().unwrap().send(at(20.)).unwrap();
        b.poll();
        assert!(ui.try_recv().is_err());
        b.update(rows("ใหม่"));
        assert!(matches!(ui.try_recv(), Ok(UiMsg::Show { anchor, .. }) if anchor == at(20.)));
        assert!(reads.try_recv().is_err());
    }

    #[test]
    fn only_the_current_presented_offer_can_take_tab() {
        use crate::engine::{Action, CompleteMode, Key};
        let (mut b, reads, ui) = fixture();
        let mut e = crate::engine::bare_engine_for_test();
        e.opts.complete = CompleteMode::Pause;
        e.en_comp = Some(typethai_core::completer::Completer::new([("help".into(), 30.)]));
        let hidden = |e: &crate::engine::Engine, b: &Bubble| e.needs_presented_rows(&Key::Tab) && !b.presented();
        assert!(!hidden(&e, &b));
        e.on_key(Key::Char('h'));
        let due = e.pause_deadline().unwrap();
        b.prepare();
        assert!(e.on_idle(due - std::time::Duration::from_millis(1)).is_empty());
        let show = |b: &mut Bubble, actions: Vec<Action>| {
            for a in actions {
                if let Action::ShowBubble(items) = a {
                    b.update(UiMsg::show(items, Default::default(), Anchor::default()));
                }
            }
        };
        show(&mut b, e.on_idle(due));
        assert!(hidden(&e, &b), "waiting for AX");
        reads.try_recv().unwrap().send(at(10.)).unwrap();
        b.poll();
        let UiMsg::Show { ready: first, .. } = ui.try_recv().unwrap() else { panic!() };
        assert!(hidden(&e, &b), "queued, not drawn");
        show(&mut b, e.on_key(Key::Char('e')).actions);
        first.store(true, Ordering::Release);
        assert!(hidden(&e, &b), "the old frame arrived late");
        let UiMsg::Show { ready, .. } = ui.try_recv().unwrap() else { panic!() };
        ready.store(true, Ordering::Release);
        assert!(!hidden(&e, &b));
        assert!(e.on_key(Key::Tab).swallow);
        assert!(e.rolls_tab(&Key::Char('s')));
        assert!(e.on_focus(false).contains(&Action::HideBubble));
        b.update(UiMsg::Hide);
        assert!(!b.presented());
        assert!(e.on_key(Key::TabUp).actions.is_empty());
    }
}
