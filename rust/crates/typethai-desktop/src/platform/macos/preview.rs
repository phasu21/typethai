//! Optional AX work runs on the background AX thread. None of these answers
//! authorizes a key. Each request has its own receiver, dropped on new input.
use super::*;
use crate::engine::{Engine, Hold};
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
    reply: Receiver<(Option<bool>, Option<Anchor>)>,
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
        let text = if matches!(request, Move) { Some(true) } else { focus::preview_text(pid) };
        let at = (text == Some(true) && (matches!(request, Hold(_) | Move) || badge && !matches!(request, Look { key: true })))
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
    let verdict = if unsafe { IsSecureEventInputEnabled() } { Some(false) } else { text };
    let text = verdict == Some(true);
    match request {
        Look { key } => {
            let mut acts = apply_look(&mut st.app.engine, key, st.bubble.presented(), verdict);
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

fn apply_look(engine: &mut Engine, key: bool, presented: bool, text: Option<bool>) -> Vec<Action> {
    // An unanswered key look must not reset a row awaiting Tab-up. The
    // release or rolled key still needs its own fresh check and presentation.
    if key && text.is_none() && presented && engine.tab_armed() { return vec![] }
    let text = text.unwrap_or(false);
    if key { engine.set_field(text) } else { engine.on_focus(text) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{bare_engine_for_test, CompleteMode, TabKey};
    use typethai_core::completer::Completer;

    fn offered(mode: TabKey) -> Engine {
        let mut e = bare_engine_for_test();
        e.opts.tab_key = mode;
        e.opts.complete = CompleteMode::Pause;
        e.en_comp = Some(Completer::new([("help".into(), 30.)]));
        e.on_key(Key::Char('h'));
        e.on_idle(e.pause_deadline().unwrap());
        assert!(e.bubble_visible());
        e
    }

    #[test]
    fn inconclusive_key_look_preserves_only_an_armed_visible_tab() {
        for mode in [TabKey::Cycle, TabKey::Accept] {
            let mut e = offered(mode);
            assert!(e.on_mac_key(Key::Tab, true).swallow);
            assert!(apply_look(&mut e, true, true, None).is_empty());
            assert!(e.bubble_visible() && e.is_bubble_key(&Key::TabUp));
            // Simulate a checked release. A duplicate must never apply another row.
            let up = e.on_mac_key(Key::TabUp, true);
            assert!(up.swallow);
            assert_eq!(up.actions.iter().filter(|a| matches!(a, Action::Replace { .. })).count(), 1);
            assert!(e.on_mac_key(Key::TabUp, true).actions.is_empty());

            for (key, presented, text) in [(true, true, Some(false)), (false, true, None), (true, false, None)] {
                let mut e = offered(mode);
                e.on_mac_key(Key::Tab, presented);
                assert!(apply_look(&mut e, key, presented, text).contains(&Action::HideBubble));
                assert!(!e.is_bubble_key(&Key::TabUp));
            }
            let mut e = offered(mode);
            assert!(apply_look(&mut e, true, true, None).contains(&Action::HideBubble));
        }
    }
}
