//! Optional AX work runs on the background AX thread. None of these answers
//! authorizes a key. Each request has its own receiver, dropped on new input.
use super::*;
use crate::engine::Hold;
use std::sync::mpsc::{self, TryRecvError};

#[derive(Clone, Copy)]
pub(super) enum Request {
    Look { key: bool },
    Badge { pin: bool },
    Move,
    Hold(Hold),
}
use Request::*;

pub(super) struct Pending {
    request: Request,
    pid: i64,
    reply: Receiver<(bool, Option<Anchor>)>,
}

pub(super) fn cancel_hold(st: &mut State) {
    if matches!(st.preview, Some(Pending { request: Hold(_), .. })) { st.preview = None }
}

pub(super) fn request(st: &mut State, request: Request) {
    let engine = &st.app.engine;
    let badge = engine.opts.input_badge && !engine.app_off() && !engine.paused && !engine.bubble_visible();
    if matches!(request, Badge { .. } | Move) && !badge { return }
    if let Some(p) = &st.preview {
        if matches!(request, Move) || matches!(p.request, Hold(_)) { return }
    }
    st.preview = None;
    let pid = st.last_pid;
    let (tx, reply) = mpsc::channel();
    let job = move || {
        let text = matches!(request, Move) || focus::background(pid) != Field::NotText;
        let at = (text && (matches!(request, Hold(_) | Move) || badge && !matches!(request, Look { key: true })))
            .then(|| autoreleasepool(|_| caret_anchor().0));
        let _ = tx.send((text, at));
    };
    if st.ax.try_send(Box::new(job)).is_ok() {
        st.preview = Some(Pending { request, pid, reply });
    }
}

pub(super) fn poll(st: &mut State) {
    let Some(pending) = st.preview.take() else { return };
    let (text, at) = match pending.reply.try_recv() {
        Ok(answer) => answer,
        Err(TryRecvError::Empty) => { st.preview = Some(pending); return }
        Err(TryRecvError::Disconnected) => return,
    };
    let Pending { request, pid, .. } = pending;
    if st.last_pid != pid || frontmost().is_none_or(|(front, _, _)| front as i64 != pid) { return }
    let text = text && !unsafe { IsSecureEventInputEnabled() };
    match request {
        Look { key } => {
            let mut acts = if key { st.app.engine.set_field(text) } else { st.app.engine.on_focus(text) };
            // Focus and placement came from this one look. Don't ask again to pin it.
            acts.retain(|a| !matches!(a, Action::Badge(true)));
            run_actions(st, acts);
            if !key && text && st.app.engine.badge_shown() { publish(st, at, true) }
        }
        Badge { pin } if text && (!pin || st.app.engine.badge_shown()) => publish(st, at, pin),
        Move if text && st.app.engine.badge_shown() => {
            if let Some(at) = at { send(UiMsg::MoveBadge(at)) }
        }
        Hold(hold) if text => st.bubble.update(UiMsg::Hold { hold: Some(hold), anchor: at }),
        _ => {}
    }
}

fn publish(st: &mut State, at: Option<Anchor>, pin: bool) {
    let Some(at) = at else { return };
    let e = &st.app.engine;
    let on = e.opts.input_badge && !e.paused && !e.app_off();
    if let Some(anchor) = crate::badge::anchor_for(on, e.bubble_visible(), || false, || at) {
        send(UiMsg::Badge { lang: source_lang(), anchor, pin });
        if pin { arm_caret_follow(st) }
    }
}
