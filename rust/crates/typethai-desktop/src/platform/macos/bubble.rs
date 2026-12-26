//! The tap decides keys and edits immediately. Only placement waits for the focused app.
//! Keep one read in flight, and at most one more due, even while AX is stalled.
use super::{send, Anchor, UiMsg};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError, TrySendError};

pub(super) struct Bubble {
    requests: SyncSender<Sender<Anchor>>,
    reply: Option<Receiver<Anchor>>,
    due: bool,
    anchor: Option<Anchor>,
    // Until the first position arrives: the latest Show, then its selection and hints.
    pending: Vec<UiMsg>,
}

impl Bubble {
    pub(super) fn start() -> Self {
        let (requests, rx) = mpsc::sync_channel::<Sender<Anchor>>(1);
        std::thread::Builder::new().name("typethai-caret".into()).spawn(move || {
            for reply in rx {
                let at = objc2::rc::autoreleasepool(|_| super::caret_anchor().0);
                let _ = reply.send(at);
            }
        }).expect("caret thread");
        Self::new(requests)
    }

    fn new(requests: SyncSender<Sender<Anchor>>) -> Self {
        Self { requests, reply: None, due: false, anchor: None, pending: vec![] }
    }

    pub(super) fn refresh(&mut self) {
        self.due = true;
        if self.reply.is_some() { return }
        let (tx, rx) = mpsc::channel();
        match self.requests.try_send(tx) {
            Ok(()) => self.reply = Some(rx),
            // A previous bubble was dismissed before the worker picked up its request. Retry next tick.
            Err(TrySendError::Full(_)) => return,
            Err(TrySendError::Disconnected(_)) => self.place(super::caret_anchor().0),
        }
        self.due = false;
    }

    pub(super) fn poll(&mut self) {
        if let Some(rx) = &self.reply {
            let at = match rx.try_recv() {
                Ok(at) => at,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => super::caret_anchor().0,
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
                self.pending.clear();
            }
            UiMsg::Show { anchor, .. } => {
                if let Some(at) = self.anchor {
                    *anchor = at;
                    send(msg);
                } else {
                    // Show resets selection, focus, space and cycle in the view, but not a held Tab.
                    self.pending.retain(|m| matches!(m, UiMsg::Hold { .. }));
                    self.pending.insert(0, msg);
                }
                self.refresh();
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
        UiMsg::Show { items: vec![item], layout: Default::default(), anchor: Anchor::default() }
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
}
