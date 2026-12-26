//! Platform-independent typing engine: per-word key buffer -> decisions -> actions for the platform layer.
//! The platform layer feeds `Key`s (already mapped to the US-QWERTY character the key would produce), and executes the
//! returned `Action`s (delete N chars + inject text, show/hide the suggestion bubble). Fully unit-testable on Linux.
use crate::backspace::{self, DeleteUnit};
use crate::bridge::BubbleLayout;
use crate::candidate::{src_of_kind, Candidate, Floors, Src};
use crate::english::English;
use crate::predict;
pub use crate::autoconvert::{looks_like_address, AutoLevel, AutoRule, AutoScore};
use crate::prefs::{normalize_word, SettingsCmd, SettingsSnap};
use crate::rank::{Ctx, How, RankLog, Row};
use crate::rewrite::{self, Captured, Job, Preset, Reply, ReqId, Run};
use std::collections::BTreeSet;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant};
use typethai_core::{completer::{thai_tail, Bigrams, Completer, Completions, Context, WordMemory}, slip::Slips, confusion::RealWords, reverse::{RevDecision, Reverse}, corrector::Corrector, detector::Detector, keymap::{en_to_th, th_to_en_map}, personal::{Feedback, PersonalModel}, reverse::th_text_to_keys, TokenDecision};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boundary { Space, Enter, Tab }
impl Boundary { pub fn text(self) -> &'static str { match self { Boundary::Space => " ", Boundary::Enter => "\n", Boundary::Tab => "\t" } } }
/// English spell checker (the OS one; see `platform::spell`). `before` is the text on the line in front of the word
/// (it ends where the word starts): macOS ranks its guesses and completions by it.
pub trait Speller {
    /// None when `word` is spelled right (or cannot be checked); else the guesses, best first.
    fn guesses(&self, before: &str, word: &str) -> Option<Vec<String>>;
    /// Words that start with `prefix`, best first (empty where the OS has no completion API).
    fn completions(&self, _before: &str, _prefix: &str) -> Vec<String> { vec![] }
}
/// How much of the line in front of a word the spell checker is given, in bytes.
const SPELL_CONTEXT: usize = 200;
/// Marks a next-word query's key: the completion queries never set this bit, so an answer arriving on the shared
/// channel can be told apart.
const NEXT_WORD_KEY: u64 = 1 << 63;
/// How much of the line before a word the predictor is given, in characters (the model reads a recent tail).
const PREDICT_BEFORE_CHARS: usize = 2000;
/// The query the predictor is asked for a word: the line, the head kept in front of it, and the word being typed, so
/// the same state is asked once and an answer for a state the user typed past is dropped.
fn query_key(line: &str, head: &str, tail: &str, thai: bool) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (line, head, tail, thai).hash(&mut h);
    h.finish()
}
/// The end of `text` the spell checker reads as a word's context: its last line, at most `SPELL_CONTEXT` bytes.
fn spell_context(text: &str) -> &str {
    let line = &text[text.rfind('\n').map_or(0, |i| i + 1)..];
    let mut at = line.len().saturating_sub(SPELL_CONTEXT);
    while !line.is_char_boundary(at) { at += 1 }
    &line[at..]
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hotkey { Undo, ForceConvert, Guess, Accept(usize), Dismiss, TogglePause,
    /// Ctrl+Opt/Alt+R: options for the selected text (other layout, spelling, AI rewrite), or with nothing selected for
    /// the word before the caret.
    Rewrite,
    /// A thumb clicked on option `i` while Shift is held: up (`true`) or down. Only a conversion of a word typed on the
    /// English keys is rated (`BubbleItem::rated_word`): down puts that word's conversion last from now on
    /// (`Engine::offer_last`), up puts it back in its place. Neither stops it being offered.
    Rate(usize, bool) }
#[derive(Clone, Debug, PartialEq)]
pub enum Key {
    /// A printable key, as the US-QWERTY char it produces (e.g. `;` for the ว key).
    Char(char),
    Backspace,
    /// Option+Backspace (macOS) / Ctrl+Backspace (Windows): delete the previous word.
    WordDelete,
    /// Cmd+Backspace (macOS): delete to the start of the line.
    LineDelete,
    Boundary(Boundary),
    /// Arrows, Home/End, PgUp/PgDn, Delete, Esc, or any shortcut with Ctrl/Alt/Cmd: resets the buffer.
    Nav,
    Hotkey(Hotkey),
    /// Tab pressed (no modifiers), auto-repeats included. Over the bubble it starts a `TabChord`, otherwise it is a word
    /// boundary.
    Tab,
    /// Tab released. Ends a `TabChord`: applies the selected row unless a digit already applied one (with
    /// `TabKey::cycles`: moves the highlight instead).
    TabUp,
    /// Shift+Tab. Moves the highlight back while a Tab tap has the keys in the bubble (`Rail::Tab`), otherwise
    /// navigation (reverse focus) as before.
    TabBack,
    /// Shift+Up / Shift+Down: move the bubble selection while it is visible, otherwise plain navigation (text selection).
    SelectPrev, SelectNext,
    /// Esc: dismisses a visible bubble (swallowed), otherwise navigation.
    Esc,
    /// Ctrl+1..3 (Control alone): applies that row while the bubble is up and `Options::pick_ctrl` is on, otherwise
    /// navigation.
    PickRow(usize),
    /// A plain arrow key. Navigation, except with `Options::pick_arrows`: Up moves into a visible bubble, then
    /// Left/Right move the selection, Up or Enter applies it and Down leaves.
    Arrow(Arrow),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrow { Up, Down, Left, Right }
/// Which kind of OS input source fits the text just inserted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputLang { Thai, Latin }
pub fn lang_of(s: &str) -> InputLang { if s.chars().any(|c| ('\u{0E00}'..='\u{0E7F}').contains(&c)) { InputLang::Thai } else { InputLang::Latin } }
/// The input source fitting inserted text; None when it has no letters of either script (only a space or punctuation
/// changed), and the current source stays.
fn layout_of(insert: &str) -> Option<InputLang> {
    let l = lang_of(insert);
    (l == InputLang::Thai || insert.chars().any(|c| c.is_ascii_alphabetic())).then_some(l)
}
/// A bubble row as the rank log keeps it: the text that would be applied, why it was offered (`th`, `en`, `typo`;
/// None for a completion, a next-word row or an AI row), the score its source computed, and the source itself.
/// The English word a token starts with (letters, with apostrophes inside; ’ is not one) and what follows it:
/// `("from", ",")` for `from,`. None when the token does not start with a letter.
fn split_word(t: &str) -> (Option<&str>, &str) {
    let b = t.as_bytes();
    if !b.first().is_some_and(u8::is_ascii_alphabetic) { return (None, t) }
    let mut end = 0;
    for (i, &c) in b.iter().enumerate() {
        if c.is_ascii_alphabetic() { end = i + 1 } else if c == b'\'' && b.get(i + 1).is_some_and(u8::is_ascii_alphabetic) { continue } else { break }
    }
    (Some(&t[..end]), &t[end..])
}
fn rank_row(c: &Candidate) -> Row {
    let r = match c.item.reason() {
        Some(Reason::Layout(InputLang::Thai)) => Some("th".into()),
        Some(Reason::Layout(InputLang::Latin)) => Some("en".into()),
        Some(Reason::Typo) => Some("typo".into()),
        None => None,
    };
    Row { w: c.item.label.clone(), r, c: c.conf.map(|v| v as f32), s: Some(c.src.label().to_string()) }
}

/// Whether the keys are in the bubble, and which key took them there. Out: keys type as usual (Tab applies the
/// highlighted row, or with `TabKey::cycles` a Tab tap moves in). Arrows: Up moved in; Left/Right choose, Enter or
/// Up apply, Down leaves. Tab: a Tab tap moved in (`TabKey::cycles`); further taps (and Shift+Tab, Left/Right)
/// choose, Space, Enter or Up apply, Down leaves. Any other key leaves and is handled as usual.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)] pub enum Rail { #[default] Out, Arrows, Tab }
/// Bubble selection: index into the visible items, wrapping. Pure state machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Selection { pub len: usize, pub idx: usize }
impl Selection {
    pub fn new(len: usize) -> Self { Selection { len, idx: 0 } }
    pub fn next(&mut self) -> usize { if self.len > 0 { self.idx = (self.idx + 1) % self.len } self.idx }
    pub fn prev(&mut self) -> usize { if self.len > 0 { self.idx = (self.idx + self.len - 1) % self.len } self.idx }
}
/// Tab held. Over the bubble Tab alone applies the selected row when released and Tab+1..3 applies that row instead;
/// elsewhere the release types the Tab. Tab+R (held `TAB_CHORD_MIN` first), or Tab held alone for `TAB_HOLD`, opens the
/// ⌃⌥R rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TabChord {
    /// Tab is up, or went down as a plain Tab (passed through).
    #[default] Up,
    /// Down over the bubble with nothing applied yet: the release applies the selected row.
    Armed,
    /// Down with no bubble: held back in case R follows or it is held for a rewrite; the release sends the Tab.
    Held,
    /// Still down after a digit picked a row or a rewrite started: the release and auto-repeats do nothing.
    Spent,
}
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Send `delete` Backspaces (counted in the engine's `delete_unit`), then type `insert`; then re-send the swallowed
    /// boundary key.
    Replace { delete: usize, insert: String, then: Option<Boundary> },
    ShowBubble(Vec<BubbleItem>),
    HideBubble,
    /// Move the bubble highlight to this row.
    Select(usize),
    /// The keys moved into the bubble (Up, or a Tab tap with `TabKey::cycles`) or out of it (`Rail::Out`).
    Focus(Rail),
    /// `TabKey::SpaceApplies`: Space now applies the highlighted option (true) or is a plain space (false), and its
    /// keycap says so. Sent when it changes; a new bubble starts at false.
    SpaceKey(bool),
    /// Switch the OS input source to fit the text just inserted (platform: no-op if already that kind).
    SwitchInput(InputLang),
    /// Hand to the rewrite worker. Answers come back through `Engine::on_reply`.
    Rewrite(Job),
    /// Show (true) or take down (false) the input-language preview: focus is in a text field nothing has been typed in
    /// yet, or typing resumed / focus left it.
    Badge(bool),
    /// Tab is being held towards `TAB_HOLD`: show how far (None: take it down).
    Hold(Option<Hold>),
    /// Tab cycle (`TabKey::Cycle`): row `.0` of `.1` is in the text, provisionally (its keycap reads `1/3`); None: the
    /// typed text is, or the cycle ended.
    Cycle(Option<(usize, usize)>),
}
/// A held Tab's progress towards opening the ⌃⌥R rows: shown from `from` (past a tap), full at `full`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hold { pub from: Instant, pub full: Instant }
impl Hold {
    /// 0 at `from`, 1 at `full`.
    pub fn progress(&self, now: Instant) -> f32 {
        let span = self.full.saturating_duration_since(self.from).as_secs_f32();
        if span <= 0.0 { return 1.0 } (now.saturating_duration_since(self.from).as_secs_f32() / span).min(1.0)
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct BubbleItem { pub label: String, pub kind: BubbleKind }
#[derive(Clone, Debug, PartialEq)]
pub enum BubbleKind {
    /// Mid-word live suggestion: replace the typed prefix with its Thai conversion (then the OS switches to Thai).
    /// `prev` > 0 (reverse phrase being edited): the `prev` committed words before the buffer are replaced too.
    Live { typed: String, thai: String, prev: usize },
    UndoConversion, Convert { typed: String, thai: String }, Typo { word: String },
    /// English real-word fix (`form` -> `from`, `your` -> `you're`) for the committed word `back` words before the last
    /// one: 1 is the word before the one just finished (its next word is known, so the row comes one word late), 0 the
    /// last word itself (a run ends after it). `typed` is that word as it is on screen; `word` replaces it.
    RealWord { back: usize, typed: String, word: String },
    /// Reverse mode, after a boundary: flip the last word plus `k` preceding Thai-looking words back to English.
    ConvertPrev { k: usize },
    /// Guess (double Tab / hotkey): replace the last `k` committed words, and the buffer `typed` when it is Some, with
    /// `targets` (one per word, in order).
    Guess { k: usize, typed: Option<String>, targets: Vec<String> },
    /// Word completion: replace what the buffer `typed` put on screen with `insert` (a Thai run keeps its head).
    Complete { typed: String, insert: String },
    /// While rewrite rows are on the bubble they are the rewrite session's whole state.
    Rewrite(RewriteRow) }
/// Why an option is offered: it was typed on the other keyboard layout and becomes text in this language, or it fixes
/// a typo. The bubble shows options grouped by it, conversions first, under a tab that names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason { Layout(InputLang), Typo }
impl BubbleItem {
    /// None for finishing the word, the AI rows and notices: what the bubble offers anyway, not a fix. Undoing a
    /// conversion converts back; a Guess that also fixes a typo is still mainly a conversion.
    pub fn reason(&self) -> Option<Reason> {
        match &self.kind {
            BubbleKind::Live { .. } | BubbleKind::Convert { .. } | BubbleKind::ConvertPrev { .. } | BubbleKind::Guess { .. } | BubbleKind::UndoConversion =>
                Some(Reason::Layout(lang_of(&self.label))),
            BubbleKind::Typo { .. } | BubbleKind::RealWord { .. } => Some(Reason::Typo),
            BubbleKind::Rewrite(RewriteRow::Fixed(why, _)) => Some(*why),
            BubbleKind::Rewrite(RewriteRow::Swap(lang, _)) => Some(Reason::Layout(*lang)),
            BubbleKind::Complete { .. } | BubbleKind::Rewrite(RewriteRow::Preset(..) | RewriteRow::Busy(_) | RewriteRow::Result(_) | RewriteRow::Notice) => None,
        }
    }
    /// The typed word a thumb rates (`Hotkey::Rate`): a finished word offered in Thai. The personal model learns the
    /// English-keys-to-Thai direction only, so nothing else is rated.
    pub fn rated_word(&self) -> Option<&str> { match &self.kind { BubbleKind::Convert { typed, .. } => Some(typed), _ => None } }
}
/// The visible rewrite phases; a bubble holds rows of one phase.
#[derive(Clone, Debug, PartialEq)]
pub enum RewriteRow {
    /// Choosing: available presets, each carrying the captured selection.
    Preset(Preset, String),
    /// Pending until `Reply::Rewritten` for this id.
    Busy(ReqId),
    /// Result: Tab pastes this full text (the label may be a preview).
    Result(String),
    /// A local fix of the selection, made on this computer: Tab pastes this full text, the selection in the other
    /// layout or with its typos fixed, as `Reason` says.
    Fixed(Reason, String),
    /// The whole selection re-typed on the other keyboard layout (`swap_layout`), whatever the detector thinks of it:
    /// offered for every selection, gibberish included. Tab pastes this full text, which is in this language.
    Swap(InputLang, String),
    /// Nothing to offer / no key / failure; the label is the message.
    Notice,
}
/// What the key handler should do with the original key event.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome { pub swallow: bool, pub actions: Vec<Action> }
impl Outcome { fn pass() -> Self { Outcome { swallow: false, actions: vec![] } } }

#[derive(Clone, Debug)]
/// `typed` = the keys (US chars); `orig` = what those keys put on screen (keys themselves, or their Thai reading when the
/// Thai layout was active = `rev`); `converted` = what we replaced it with.
/// `with_prev`: how many preceding words this conversion also flipped (undo restores them too).
/// `boundary` is None for a word converted mid-word (Guess on the buffer): what is typed next follows it directly.
struct Committed { typed: String, orig: String, converted: Option<String>, boundary: Option<Boundary>, rev: bool, with_prev: usize,
    /// Extra boundaries typed after this word (more spaces / Enters) while it is still the last word.
    extra: String,
    /// Already given to the word memory (see `settle`).
    learned: bool,
    /// Converted by "Auto-convert when sure" with no key pressed: an undo of it is remembered (`Engine::auto_undone`).
    auto: bool }
impl Committed {
    /// The word as it is on screen now.
    fn shown(&self) -> &str { self.converted.as_deref().unwrap_or(&self.orig) }
    /// On screen as typed: not converted, or "converted" to itself only to carry the undo of a real-word fix of the
    /// word before it (`Engine::apply_real_word`).
    fn as_typed(&self) -> bool { self.converted.as_ref().is_none_or(|c| *c == self.orig) }
    /// Everything after the word on screen: its boundary plus any extra spaces/newlines.
    fn after(&self) -> String { format!("{}{}", self.boundary.map_or("", Boundary::text), self.extra) }
}

pub struct Options {
    /// "Auto-convert when sure" (off by default): a finished word the engine is sure was typed on the wrong layout is
    /// converted at its boundary with no key pressed, when the platform says the field is safe (`Engine::auto_safe`).
    /// `auto_level` says how sure (`AutoLevel::rule`).
    pub auto_convert: bool, pub auto_level: AutoLevel, pub switch_input: bool, pub suggest_band: f64, pub typo_suggestions: bool, pub context_words: usize,
    /// Live (mid-word) bubble: show when the current prefix's flip probability > `live_show` and the prefix has at
    /// least `live_min_len` keys. `live_show` matches the post-space suggestion band, and `live_stable` is 1, so the
    /// bubble appears on the keystroke that crosses the band. Space is not required. Two keys are too few: English
    /// prefixes like `wo` / `fu` read as ไน / ดี with p > 0.95, so 2-key words are offered after Space instead.
    pub live: bool, pub live_show: f64, pub live_min_len: usize, pub live_stable: usize,
    /// Reverse direction (English typed on the Thai layout): auto-convert at a boundary above `rev_auto`, live bubble
    /// above `rev_live` (calibrated on dev, see README v11).
    pub rev_auto: f64, pub rev_live: f64,
    /// Lower reverse band, offered only after a pause or at a boundary: a known English word of `REV_SUGGEST_LEN`+ keys
    /// whose Thai reading is not a dictionary word (`stab` -> หะฟิ scores 0.76).
    pub rev_suggest: f64,
    /// A word left as Thai is offered together with the next word (in the live bubble, and again after Space)
    /// when that next word is confident and this word's probability with that right context is above `rev_prev`.
    pub rev_prev: f64,
    /// Word completion: `Typing` shows it on a keystroke when the top word's share of the prefix's frequency is at
    /// least `complete_conf`; `Pause` shows it, ungated, once no key came for `complete_idle`.
    pub complete: CompleteMode, pub complete_conf: f64, pub complete_idle: Duration,
    /// The display trigger: per-source confidence floors. Every other source is kept (log-only). No margin yet.
    pub floors: Floors,
    /// How long Tab is held on its own to open the ⌃⌥R rows (`TAB_HOLD_CHOICES_MS`).
    pub tab_hold: Duration,
    /// Learn the words the user finishes and rank completions by them; off neither learns nor uses what was learned.
    pub learn_words: bool,
    /// Offer the word the personal word n-gram predicts from the words around it, beside the dictionary completions.
    /// Off means the model is not even started: nothing is read from or written to its state file.
    pub predict: bool,
    pub accept: AcceptKeys,
    /// What a Tab tap over the bubble does, and when Space applies (`TabKey`). Held Tab (Tab+1..3, the ⌃⌥R rows) is the
    /// same whatever the choice.
    pub tab_key: TabKey,
    /// Ctrl+1..3 picks a bubble row.
    pub pick_ctrl: bool,
    /// The arrow keys can pick from the bubble, like Windows text suggestions: Up while it shows moves into it,
    /// Left/Right pick, Enter or Up again applies, Down / Esc / typing leave. Until Up the arrows are navigation, and
    /// off they always are.
    pub pick_arrows: bool,
    /// The input-language badge at the caret when the input source changes; read by the platform layer. The badge also
    /// pins while focus sits in a text field nothing has been typed in yet, and comes back after `badge_idle`.
    pub input_badge: bool,
    /// How long a typing pause brings the input-language preview back (`Engine::on_idle`); the platform's timer ticks
    /// every 25 ms. None: never — it shows when focus lands in a text field and stays until typing, but a pause does
    /// not bring it back. Settings offers `Off` and `BADGE_IDLE_CHOICES_MS`.
    pub badge_idle: Option<Duration>,
    /// A pause after a word (after a space in English) offers the word likely to follow it (with completion on).
    pub next_word: bool,
    /// How the keys typed may differ from the word meant, for completion and spelling rows; None reads them as typed.
    pub slips: Option<Slips>,
    /// How the bubble lays out word options; the engine only stores it for Settings and the platform layer.
    pub bubble: BubbleLayout,
}
impl Default for Options { fn default() -> Self { Options { auto_convert: false, auto_level: AutoLevel::default(), switch_input: true, suggest_band: 0.5, typo_suggestions: true, context_words: 8,
live: true, live_show: LIVE_SHOW, live_min_len: 3, live_stable: 1, rev_auto: REV_AUTO, rev_live: REV_LIVE, rev_suggest: REV_SUGGEST, rev_prev: REV_PREV,
    complete: CompleteMode::default(), complete_conf: 0.4, complete_idle: Duration::from_millis(COMPLETE_IDLE_DEFAULT_MS), floors: Floors::default(), tab_hold: TAB_HOLD, learn_words: true, predict: true, accept: AcceptKeys::Tab, tab_key: TabKey::SpaceApplies, pick_ctrl: false, pick_arrows: true, input_badge: true, badge_idle: Some(Duration::from_millis(BADGE_IDLE_DEFAULT_MS)), next_word: true, slips: Some(Slips::default()), bubble: BubbleLayout::default() } } }
/// Pause lengths Settings offers, shortest first (the capture timer ticks every 25 ms). The default is the shortest, so
/// the bubble comes up as soon as typing stops; under the gap between keys in fluent typing it can flash mid-word, and
/// 250 ms or more keeps it away until a real pause.
pub const COMPLETE_IDLE_CHOICES_MS: [u64; 6] = [50, 100, 150, 250, 400, 600];
pub const COMPLETE_IDLE_DEFAULT_MS: u64 = COMPLETE_IDLE_CHOICES_MS[0];
/// When word completions appear in the bubble.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)] pub enum CompleteMode { Off, #[default] Pause, Typing }
/// What a key or a pause asks of the completion rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    /// A key in `CompleteMode::Typing`: rows nobody waited for, so a Thai tail needs 3 chars and `complete_conf`.
    Typing,
    /// A key while rows from a pause are up: they follow the word in place instead of going until the next pause.
    Refresh,
    /// The pause in `CompleteMode::Pause`: a Thai tail needs 2 chars, rows are ungated, and the spell checker tops them
    /// up. An English word is asked from its first letter whatever the ask (see `completion_rows`).
    Pause,
}
impl Ask {
    /// The Thai tail the rows read: while typing, nobody waited for the rows, so a tail needs 3 keys; the pause and the
    /// keys that follow it ask from the first key. English is asked from its first letter whatever the ask (see
    /// `completion_rows`), and `complete_conf` keeps Typing-mode rows away unless one word really is the favourite.
    fn min_len(self) -> usize { if self == Ask::Typing { 3 } else { 1 } }
    fn gated(self) -> bool { self == Ask::Typing }
    /// The spell checker takes ~0.85 ms a call, and a slow tap callback gets the tap disabled: keys never call it.
    fn spells(self) -> bool { self == Ask::Pause }
}
/// Keys that apply the highlighted bubble row. Tab (and Tab held + 1..3) always does. `TabOrSpace`: Space also applies
/// a live conversion row, then types the space; over any other row Space is a plain word boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)] pub enum AcceptKeys { #[default] Tab, TabOrSpace }
/// What a Tab tap over the bubble does (Settings > Word suggestions > Tab key).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TabKey {
    /// Space applies the highlighted option while it finishes or fixes the word being typed (`Engine::space_applies`);
    /// a Tab tap moves the highlight to the next option (Shift+Tab back, wrapping), and Space then applies that one.
    /// Over anything else (next-word rows, the ⌃⌥R rows, a word already finished) Space is a plain space and the first
    /// Tab tap highlights the first option, as with `Highlight`.
    #[default] SpaceApplies,
    /// 0.5.23: a Tab tap moves into the bubble on the highlighted option, each further tap highlights the next
    /// (Shift+Tab back, wrapping), and Space (or Enter) applies it. Without a Tab tap Space is a plain space.
    Highlight,
    /// A Tab tap applies the highlighted option, as before 0.5.23.
    Accept,
    /// Tab cycle (prototype, `docs/tab-cycle.md`): a Tab tap puts the next option into the text in place of the typed
    /// word, provisionally (Shift+Tab back, wrapping through the typed text); typing on keeps it, Esc puts the typed
    /// text back.
    Cycle,
}
impl TabKey {
    /// A Tab tap moves a highlight (or, `Cycle`, the option in the text) instead of applying.
    pub fn cycles(self) -> bool { self != TabKey::Accept }
}
/// A Tab cycle in progress (`TabKey::Cycle`): one bubble row's text is on screen in place of the original, and the
/// engine's own view of the line is untouched until a key commits it.
#[derive(Clone, Debug)]
struct Cycle {
    /// Per bubble row: the text it replaces (ending at the caret) and the text it puts there (`Engine::row_edit`); None
    /// for a row Tab skips.
    edits: Vec<Option<(String, String)>>,
    /// The original text every edit reaches back into: the longest replaced text.
    window: String,
    /// The row in the text now; None: the text as typed.
    at: Option<usize>,
}
impl Cycle {
    /// The end of the line with row `at` in it (`window` with that row's edit made).
    fn tail(&self, at: Option<usize>) -> String {
        match at.and_then(|i| self.edits.get(i)?.as_ref()) {
            Some((old, new)) => format!("{}{new}", &self.window[..self.window.len() - old.len()]),
            None => self.window.clone(),
        }
    }
    /// The next row Tab puts in (`fwd`) or Shift+Tab does, wrapping through the typed text (None).
    fn step(&self, fwd: bool) -> Option<usize> {
        let n = self.edits.len();
        let mut pos = self.at.unwrap_or(n);
        loop {
            pos = if fwd { (pos + 1) % (n + 1) } else { (pos + n) % (n + 1) };
            if pos == n { return None }
            if self.edits[pos].is_some() { return Some(pos) }
        }
    }
}
/// Same band as the suggestion shown after Space (`suggest_band`), so a word that would be offered at the boundary
/// is offered while it is still being typed.
pub const LIVE_SHOW: f64 = 0.5;
/// Band for a forward conversion that is not a dictionary word (a prefix, a phrase, or nonsense); the old live
/// threshold tuned on dev with `--eval-live`.
pub const STRICT_BAND: f64 = 0.9;
/// Reverse auto-convert threshold: false flips on dev Thai (wiki, chat, typo'd) <= 0.1%.
pub const REV_AUTO: f64 = 0.98;
/// Reverse live-bubble threshold.
pub const REV_LIVE: f64 = 0.98;
/// With the conditions on `Options::rev_suggest`: 0 of 9,433 Thai words, prefixes and joins of the model's top 3,000
/// Thai words, typed on the Thai layout, are offered, against 4,835 of the top 5,000 English words of 4+ letters
/// (2,165 at `REV_LIVE`).
pub const REV_SUGGEST: f64 = 0.6;
pub const REV_SUGGEST_LEN: usize = 4;
/// How long Tab must be down before R makes Tab+R. Fast typing rolls Tab into the next key in less: that R is typed.
pub const TAB_CHORD_MIN: Duration = Duration::from_millis(150);
/// Tab held this long on its own opens the ⌃⌥R rows, like the hotkey: the selection, or the word before the caret.
/// `Options::tab_hold` is one of the choices Settings offers; the default is the quickest. It stays past
/// `TAB_CHORD_MIN`: a tap is shorter, and the indicator needs a moment to fill.
pub const TAB_HOLD_CHOICES_MS: [u64; 6] = [200, 250, 350, 500, 750, 1000];
pub const TAB_HOLD_DEFAULT_MS: u64 = TAB_HOLD_CHOICES_MS[0];
pub const TAB_HOLD: Duration = Duration::from_millis(TAB_HOLD_DEFAULT_MS);
/// The least share of the corpus pairs after a word that a next word needs to be offered.
const NEXT_WORD_SHARE: f64 = 0.2;
/// The user's own pairs (`WordMemory`) offer a next word finished after that word at least twice: two finishes decay
/// to this after about 20,000 words. Theirs come first, best first, and the corpus fills what is left.
const NEXT_WORD_MINE: f64 = 1.5;
/// Next words offered at once. Beside the layout flip of the word just typed they make a fourth row (`ok ` → นา |
/// lets | done | cool), which has no digit shortcut.
const NEXT_WORDS: usize = 3;
/// Retroactive previous-word flip threshold (only when the next word auto-flips).
pub const REV_PREV: f64 = 0.8;
/// English words offered back from the Thai layout whatever the model says, because their Thai reading is a real word
/// (`ok` -> นา). Words on the don't-translate list are offered the same way.
pub const REV_ALWAYS: [&str; 2] = ["ok", "it"];
/// Offered back from the Thai layout once Space ends exactly these keys, that word alone, whatever the model says
/// (`go` -> เน, which is no Thai word). Not `REV_ALWAYS`: those show at a pause, and เน starts เนื้อ, เนี่ย, เน็ต…
const REV_AT_SPACE: [&str; 1] = ["go"];
/// Pauses Settings offers for the input-language preview to come back after: long enough to read as a real stop, and
/// past the pause that brings up word completions. The default is the second: two seconds.
pub const BADGE_IDLE_CHOICES_MS: [u64; 5] = [1000, 2000, 3000, 5000, 10000];
pub const BADGE_IDLE_DEFAULT_MS: u64 = BADGE_IDLE_CHOICES_MS[1];

pub struct Engine {
    /// Reverse-direction model; None disables it (the engine then ignores keys while Thai is active).
    pub rev: Option<Reverse>,
    /// The OS input source is Thai: words are scored in the reverse direction.
    thai_active: bool,
    pub det: Detector, pub personal: PersonalModel, pub corrector: Option<Corrector>, pub opts: Options,
    pub paused: bool,
    /// The app in front is on the user's don't-use-typeThai list: every key passes through untouched, nothing is shown
    /// and nothing is learned, as if the field were a password field.
    off: bool,
    word: String,
    /// The last key was a Tab that inserted itself: a second Tab runs Guess.
    tab_pending: bool,
    tab: TabChord,
    /// When Tab went down into `Armed` or `Held`.
    tab_at: Option<Instant>,
    /// The hold indicator is up (`Action::Hold`).
    hold_up: bool,
    /// The bubble was opened by ⌃⌥R and offers something to apply: Enter applies the highlighted row, like Tab.
    fixing: bool,
    line: Vec<Committed>,
    /// Index of the first word of the current line in `line` (after Enter the last word is kept so Tab still applies).
    line_start: usize,
    /// Items currently on the bubble (accept by index).
    bubble: Vec<BubbleItem>,
    /// The rows on the bubble in display order, with the scores and sources the trigger saw. Same length and order as
    /// `bubble`; apply paths read `bubble`, and nothing but `show_candidates` writes either.
    shown: Vec<Candidate>,
    sel: Selection,
    /// The keys are in the bubble (Up, or a Tab tap with `TabKey::cycles`, moved them in). Only while it shows.
    rail: Rail,
    /// The last `Action::SpaceKey` sent: the bubble's keycap says Space applies.
    space_hint: bool,
    /// Esc took the bubble down: nothing comes back up (a pause, a late model answer) until the next key.
    hushed: bool,
    live_streak: usize,
    /// The visible bubble is a live (mid-word) suggestion.
    live: bool,
    /// Words in the offered phrase (current buffer or last committed word, plus earlier words); 0 = nothing pending.
    /// Lets Backspace keep offering what is left of a phrase.
    phrase: usize,
    pub events_since_save: usize,
    /// English key tokens the user does not want translated (`ok` stays as typed, not `นา`).
    pub never: BTreeSet<String>,
    /// English key tokens whose conversion the user rated down (`Hotkey::Rate`): still offered, after every other
    /// option (`ok ` → lets | done | cool | นา).
    pub offer_last: BTreeSet<String>,
    /// Words whose automatic conversion was undone (`normalize_word` keys, prefs.json `auto_undone`): never converted
    /// automatically again (the bubble still offers them).
    pub auto_undone: BTreeSet<String>,
    /// Set by the platform before each key: focus is in a text field accessibility confirmed, and not a password field.
    /// False until told, so a host that cannot tell never converts on its own.
    pub auto_safe: bool,
    /// The app in front is a terminal or a code editor (`autoconvert::excluded_app`), set with the app.
    pub auto_app_excluded: bool,
    /// `never` / `offer_last` changed outside Settings: the host saves prefs.json.
    pub prefs_dirty: bool,
    /// English spelling suggestions for words left as typed; None disables them.
    pub speller: Option<Box<dyn Speller + Send>>,
    /// prefs.json "rewrite". The API key is not here; only the rewrite worker reads it.
    pub rewrite: rewrite::Config,
    /// prefs.json "check_updates": look for a new release at launch and every few hours. Read by `update`.
    pub check_updates: bool,
    /// The selection read in flight. Only Some while the bubble is empty (the one rewrite phase with no rows).
    capturing: Option<ReqId>,
    last_req: ReqId,
    /// Word completion sources; None disables that language.
    pub thai_comp: Option<Completer>, pub en_comp: Option<Completer>,
    english: English,
    /// Corpus word pairs that rank completions after the previous word; None ranks without them.
    pub thai_bigrams: Option<Bigrams>, pub en_bigrams: Option<Bigrams>,
    /// English real-word fixes (`their` -> `there`) scored over `en_bigrams`; None (no English pairs or frequencies in
    /// the model) offers none. Behind `Options::typo_suggestions`, like the spelling rows.
    pub real_words: Option<RealWords>,
    /// The words this user finished (words.json). Shared with the save thread, which serialises a snapshot; learning
    /// while a save is still running copies it first.
    pub words: Arc<WordMemory>,
    /// The last Char / Backspace, until `on_idle` has handled the pause after it.
    last_key: Option<Instant>,
    /// Focus is in a text field (the platform's gate): the input-language preview shows there and nowhere else.
    focus: bool,
    /// The preview is up (`Action::Badge(true)`); a key, focus leaving, the bubble or a hold takes it down.
    badge_up: bool,
    /// The last keystroke (`on_keystroke`): the preview comes back `Options::badge_idle` after it (never, when None).
    typed_at: Option<Instant>,
    /// Esc / Dismiss: no completions until the next word boundary.
    comp_muted: bool,
    /// The row the spell checker put first at the last pause (what it inserts): a key keeps it first while it still fits.
    spell_lead: Option<String>,
    /// Contextual word prediction: the personal word n-gram on its own thread (`predict.rs`). None when the setting is
    /// off or the state could not be opened; the rows it offers are added to the completion rows.
    pub predict: Option<predict::Predict>,
    /// The query the predictor was last asked (`key`, the word being typed, and whether the buffer reads as Thai), the
    /// answer it gave (`key`, its confidence, the whole word), and the word last shown with its confidence, which stays
    /// while the word is typed through: a ghost must not move under the user's fingers.
    pred_ask: Option<(u64, String, bool)>, pred_answer: Option<(u64, f64, String)>, pred_shown: Option<(String, bool, String, f64)>,
    /// An answer for the word being typed came in and no rows have taken it yet: a poll that does not rebuild the rows
    /// (the next-word rows' own) can take it, and the next idle tick shows it then.
    pred_unshown: bool,
    /// The next-word query asked for this line state (its key), and its answer: the key, confidence, word.
    pred_next_ask: Option<u64>, pred_next_answer: Option<(u64, f64, String)>,
    /// The finished line has been given to the predictor (a line is learned once).
    line_learned: bool,
    /// What one Backspace removes in the focused app; the platform sets it when another app gets the keys.
    pub delete_unit: DeleteUnit,
    /// The bubble offers this run made and the row applied to each (`rank.rs`): what `--rank-report` measures and what
    /// a ranker would be trained on. Nothing reads it while you type, and **Learn from my typing** off stops it.
    pub rank: RankLog,
    /// How the row being applied was picked; `Hotkey::Accept` alone cannot tell a click from a number. Taken (back to
    /// `How::Other`) by every apply.
    pick: How,
    /// A Tab cycle is in progress (`TabKey::Cycle`).
    cycle: Option<Cycle>,
    /// This key's edit only put the typed text back: no input-source switch for it.
    quiet: bool,
}

impl Engine {
    pub fn new(det: Detector, personal: PersonalModel, corrector: Option<Corrector>, opts: Options) -> Self {
        Engine { rev: None, thai_active: false, det, personal, corrector, opts, paused: false, off: false, word: String::new(), tab_pending: false, tab: TabChord::Up, tab_at: None, hold_up: false, line: vec![], line_start: 0, bubble: vec![], shown: vec![], sel: Selection::default(), rail: Rail::Out, space_hint: false, hushed: false, live_streak: 0, live: false, phrase: 0, events_since_save: 0, never: BTreeSet::new(), offer_last: BTreeSet::new(), auto_undone: BTreeSet::new(), auto_safe: false, auto_app_excluded: false, prefs_dirty: false, speller: None, rewrite: rewrite::Config::default(), check_updates: true, capturing: None, last_req: ReqId::default(), thai_comp: None, en_comp: None, english: English::default(), thai_bigrams: None, en_bigrams: None, real_words: None, words: Arc::default(), last_key: None, focus: false, badge_up: false, typed_at: None, comp_muted: false, spell_lead: None, predict: None, pred_ask: None, pred_answer: None, pred_unshown: false, pred_shown: None, pred_next_ask: None, pred_next_answer: None, line_learned: false, delete_unit: DeleteUnit::default(), rank: RankLog::default(), pick: How::default(), fixing: false, cycle: None, quiet: false }
    }
    /// Completion sources from the model; English only when it carries English word frequencies (TTM section 11).
    pub fn load_completers(&mut self, m: &mut typethai_core::ModelFiles) {
        self.thai_comp = Some(m.thai_completer());
        self.en_comp = (!m.english_freq.is_empty()).then(|| m.english_completer());
        // the detector the classifier reads has no brands (`learn_detector`): the English rule takes them from the model
        self.english.add(&m.english_words); self.english.add(&m.brands);
        // taken, not cloned: loaded pairs take tens of MB
        self.thai_bigrams = Some(std::mem::take(&mut m.th_bigrams)).filter(|b| !b.is_empty());
        self.en_bigrams = Some(std::mem::take(&mut m.en_bigrams)).filter(|b| !b.is_empty());
        self.real_words = (self.en_bigrams.is_some() && !m.english_freq.is_empty()).then(|| RealWords::new(&m.english_freq));
    }
    pub fn buffer(&self) -> &str { &self.word }
    pub fn thai_active(&self) -> bool { self.thai_active }
    /// Platform reports the active input source before each key. A change starts a new word (the line and a visible
    /// bubble are kept, so undo / Tab still work right after a conversion switched the layout).
    pub fn set_thai_active(&mut self, on: bool) { if on != self.thai_active { self.thai_active = on; self.word.clear(); self.live_streak = 0; } }
    /// The app in front was added to / removed from the don't-use-typeThai list (`App::set_front_app`). Turning it off
    /// takes down whatever is on screen (a bubble, the preview) and starts a fresh, empty state; nothing is offered or
    /// learned again until it is turned back on. Returns the actions that take that down.
    pub fn set_app_off(&mut self, off: bool) -> Vec<Action> {
        if self.off == off { return vec![] }
        self.off = off;
        let mut a = self.reset();
        a.extend(self.hide_badge());
        a
    }
    pub fn app_off(&self) -> bool { self.off }
    /// The platform's gate looked at focus: it is (`text`) or is not in a text field. Focus landing in one shows the
    /// input-language preview and keeps it up: nothing has been typed there yet, so the language about to be typed is
    /// what the user needs to see. Focus leaving a text field takes it down, and the bubble with it (`left_field`).
    pub fn on_focus(&mut self, text: bool) -> Vec<Action> {
        self.focus = text; self.typed_at = None;
        if !text { return self.left_field() }
        if self.off { return self.hide_badge() }
        self.badge_show()
    }
    /// The platform's gate looked at focus after a keystroke that may have moved it (Tab, ⌘K), so this is not a focus
    /// the user made: the verdict decides whether the preview may be up at all, and one that is up goes when it is no
    /// longer a text field. Typing just happened, so nothing is shown on the spot — the pause after it shows the
    /// preview, on a caret that has settled (the keystroke may have scrolled or laid the field out under it).
    pub fn set_field(&mut self, text: bool) -> Vec<Action> {
        self.focus = text;
        if text { vec![] } else { self.left_field() }
    }
    /// Focus is no longer in a text field: whatever is on screen there goes — the bubble (left up over a field the user
    /// has gone from, it reads as typeThai having frozen), a held Tab's indicator and the preview — and the state starts
    /// fresh, as for a click elsewhere.
    fn left_field(&mut self) -> Vec<Action> {
        let mut a = self.reset();
        a.extend(self.hide_badge());
        a
    }
    /// The key hook was off for a moment (macOS switches an event tap off when its callback overruns, which a loaded
    /// machine or an app slow to answer Accessibility brings about): keys typed meanwhile — an Enter, a click — went to
    /// the app unseen, so the rows and the preview on screen are about text that may be gone. Take them down and start
    /// fresh, as for a click elsewhere.
    pub fn keys_missed(&mut self) -> Vec<Action> { self.left_field() }
    /// A keystroke the user made, however the platform then routes it (a converted key, a bypassed one, one of ours):
    /// typing takes the preview down, and it comes back `Options::badge_idle` later if focus is still in a text field
    /// (or not at all, when that is None).
    pub fn on_keystroke(&mut self, now: Instant) -> Vec<Action> {
        if self.off || !self.focus { return vec![] }
        self.typed_at = Some(now);
        self.hide_badge()
    }
    /// The preview is up (`Action::Badge(true)`): the platform layer keeps it on the caret while it is.
    pub fn badge_shown(&self) -> bool { self.badge_up }
    /// Show the input-language preview: one action per time it goes up, and never where the bubble has the window or
    /// typeThai is off in the app in front.
    fn badge_show(&mut self) -> Vec<Action> {
        if self.badge_up || self.paused || self.off || !self.opts.input_badge || self.bubble_visible() { return vec![] }
        self.badge_up = true; vec![Action::Badge(true)]
    }
    /// Take the preview down, if it was up: for typing and for focus leaving (above), and for a pause (the pause
    /// branch of `on_key`).
    fn hide_badge(&mut self) -> Vec<Action> { std::mem::take(&mut self.badge_up).then_some(Action::Badge(false)).into_iter().collect() }
    /// What `typed` keys put on screen in the current mode, and what a conversion would replace it with.
    fn screen_of(&self, typed: &str) -> String { if self.thai_active { en_to_th(typed) } else { typed.to_string() } }
    /// Replace `old`, the text right before the caret, with `new`; what they share stays on screen.
    fn replace(&self, old: &str, new: &str, then: Option<Boundary>) -> Action {
        let (delete, insert) = backspace::edit(old, new, self.delete_unit);
        Action::Replace { delete, insert: insert.to_string(), then }
    }
    /// Reverse line probabilities for the reverse-mode tail of the line plus `last` (None without a model).
    fn rev_line_probs_with(&self, last: &str) -> Option<Vec<f64>> {
        let r = self.rev.as_ref()?;
        let tail: Vec<&str> = self.line[self.line_start.min(self.line.len())..].iter().rev().take_while(|c| c.rev).take(self.opts.context_words).map(|c| c.typed.as_str()).collect::<Vec<_>>().into_iter().rev().chain([last]).collect();
        Some(r.line_probs(&r.decide_line(&self.det, &tail)))
    }
    /// How many preceding unconverted reverse words belong with `typed` (e.g. "i" once "need" follows it).
    fn rev_prev_count(&self, typed: &str) -> usize {
        let Some(probs) = self.rev_line_probs_with(typed) else { return 0 };
        let mut k = 0;
        while k < 3 && k + 1 < probs.len() && self.line.len() > self.line_start + k {
            let c = &self.line[self.line.len() - 1 - k];
            let key = c.typed.to_lowercase();
            if !c.rev || c.converted.is_some() || self.never.contains(&key) || probs[probs.len() - 2 - k] <= self.opts.rev_prev { break }
            k += 1;
        }
        k
    }
    /// Reverse words to put in front of the live bubble. Forward suggestions stay on the current word.
    fn live_prev(&self) -> usize {
        if !self.thai_active { return 0 }
        let typed = self.word.clone();
        self.rev_prev_count(&typed)
    }
    /// Reverse P(English intended) for `last` given the reverse-mode words before it on the line.
    pub fn rev_prob(&self, last: &str) -> (f64, bool) {
        self.rev_score(last).map_or((0.0, false), |(p, d)| (p, d.convertible))
    }
    /// The English text a reverse conversion should insert: the typed keys, or their best spelling when they
    /// are a typo of a known English word.
    fn rev_target(&self, typed: &str) -> String {
        self.en_items("", typed, None).first().map(|i| i.label.clone()).unwrap_or_else(|| typed.to_string())
    }
    fn rev_score(&self, last: &str) -> Option<(f64, RevDecision)> {
        let r = self.rev.as_ref()?;
        let tail: Vec<&str> = self.line[self.line_start.min(self.line.len())..].iter().rev().take_while(|c| c.rev).take(self.opts.context_words).map(|c| c.typed.as_str()).collect::<Vec<_>>().into_iter().rev().chain([last]).collect();
        let mut ds = r.decide_line(&self.det, &tail); let p = *r.line_probs(&ds).last()?;
        Some((p, ds.pop()?))
    }
    /// The `rev_suggest` band (see there), for a pause or a boundary.
    fn rev_suggestable(&self, typed: &str) -> bool {
        if self.blocked(typed) || typed.chars().count() < REV_SUGGEST_LEN || !typed.chars().all(|c| c.is_ascii_alphabetic()) { return false }
        // A known English word, a typo of one the spell checker flags, or a typo of one the completer knows.
        let known = self.en_comp.as_ref().is_some_and(|c| c.has(typed));
        let near = self.en_comp.as_ref().is_some_and(|c| c.has_near(typed, 1.0));
        let spell = !self.en_items("", typed, None).is_empty();
        if !known && !near && !spell { return false }
        self.rev_score(typed).is_some_and(|(p, d)| d.convertible && !d.th_word && p > self.opts.rev_suggest)
    }
    pub fn bubble_visible(&self) -> bool { !self.bubble.is_empty() }
    pub fn selected(&self) -> usize { self.sel.idx }
    /// Called after the platform's focus checks. Tab-down only arms the
    /// current offer. Its frame may arrive up to the release or rolled key.
    #[cfg(target_os = "macos")]
    pub(crate) fn on_mac_key(&mut self, key: Key, presented: bool) -> Outcome {
        if !presented && self.bubble_visible() {
            match key {
                Key::Tab | Key::Esc | Key::Hotkey(Hotkey::Dismiss) => {}
                Key::TabUp if self.tab != TabChord::Armed => {}
                Key::Char('r' | 'R') if self.rewrite_chord() => {}
                _ if self.tab == TabChord::Armed && (key == Key::TabUp || self.rolls_tab(&key)) => {
                    // The physical down was swallowed. Forget unseen rows and
                    // use the ordinary Tab path, including Tab before a rolled
                    // character. Never queue an edit for a later frame.
                    let mut actions = self.reset();
                    self.tab = TabChord::Held;
                    let mut out = self.on_key(key);
                    actions.append(&mut out.actions);
                    out.actions = actions;
                    return out
                }
                _ if self.is_bubble_key(&key) || matches!(key, Key::Hotkey(Hotkey::Accept(_) | Hotkey::Rate(..))) => {
                    return Outcome { swallow: false, actions: self.reset() }
                }
                _ => {}
            }
        }
        self.on_key(key)
    }

    /// Only a pending row choice, never an ordinary Tab, spent chord or active cycle alone.
    #[cfg(target_os = "macos")]
    pub(crate) fn tab_armed(&self) -> bool { self.tab == TabChord::Armed && self.bubble_visible() }

    /// A letter rolled over Tab can commit an edit just like Tab-up.
    #[cfg(target_os = "macos")]
    pub(crate) fn rolls_tab(&self, key: &Key) -> bool {
        self.tab_down() && matches!(key, Key::Char(_) | Key::Boundary(_))
    }

    /// Keys the platform must route to the engine even when it would otherwise bypass it (Thai layout active, secure
    /// field check): the bubble controls while the bubble is up, the keys of a held Tab, and Space when it applies a live
    /// row (a layout change clears the buffer first, so a stale row never pulls Space in).
    pub fn is_bubble_key(&self, k: &Key) -> bool {
        if self.off { return false }
        (self.bubble_visible() && matches!(k, Key::Tab | Key::SelectPrev | Key::SelectNext | Key::Esc))
            || (self.tab != TabChord::Up && matches!(k, Key::Tab | Key::TabUp | Key::Char('1'..='3' | 'r' | 'R')))
            || (*k == Key::Boundary(Boundary::Space) && self.space_accepts())
            || (matches!(k, Key::PickRow(_)) && self.picks_rows())
            || (*k == Key::Boundary(Boundary::Enter) && self.fixing && self.bubble_visible())
            || (self.bubble_visible() && self.is_arrow_key(k))
            || (self.rail == Rail::Tab && self.bubble_visible() && matches!(k, Key::Boundary(Boundary::Space) | Key::TabBack))
            // a Tab cycle: its controls, and keys that end it without typing, may not bypass the engine; a key that types
            // still goes through the platform's field checks (a password field resets, leaving the text as shown)
            || (self.cycle.is_some() && !matches!(k, Key::Char(_) | Key::Boundary(_)))
    }
    /// `TabKey::SpaceApplies`: Space applies the highlighted option, with the keys outside the bubble. Only while a word
    /// is being typed and the option finishes or fixes it (`finishes_word`) in the script on screen (`converts`: never a
    /// conversion); never over the ⌃⌥R rows, so a Space over a selection types as usual.
    fn space_applies(&self) -> bool {
        self.opts.tab_key == TabKey::SpaceApplies && self.rail == Rail::Out && !self.fixing && !self.rewriting() && !self.word.is_empty()
            && self.bubble.get(self.sel.idx).is_some_and(|b| self.finishes_word(b) && (!self.converts(b) || self.space_is_auto())) && !self.live_undone()
    }
    /// The highlighted row is the live conversion of a word whose automatic conversion the user undid: Space is a plain
    /// space there (Tab still applies it), or Space would keep converting what was taken back.
    fn live_undone(&self) -> bool {
        matches!(self.bubble.get(self.sel.idx), Some(BubbleItem { kind: BubbleKind::Live { .. }, .. }))
            && normalize_word(&self.word).is_some_and(|k| self.auto_undone.contains(&k))
    }
    /// Space applies the highlighted live row of a word "Auto-convert when sure" would convert anyway: that is the
    /// automatic conversion, so an undo of it is remembered like one made at the boundary.
    fn space_is_auto(&self) -> bool {
        matches!(self.bubble.get(self.sel.idx), Some(BubbleItem { kind: BubbleKind::Live { .. }, .. })) && self.auto_now(&self.word)
    }
    /// `b` puts the word in the other layout: a live conversion, or a completion or typo fix in the other script than
    /// the text on screen (`ภาษา` for the keys `ihk`). `space_applies` never takes one: Space, Enter and punctuation pass
    /// through, and only Tab (then Space), ⌃⌥1-3, auto-convert or the opt-in Accept with: Tab or Space convert.
    fn converts(&self, b: &BubbleItem) -> bool {
        let out = match &b.kind {
            BubbleKind::Live { .. } => return true,
            BubbleKind::Complete { insert, .. } => insert,
            BubbleKind::Typo { word } => word,
            _ => return false,
        };
        lang_of(out) != lang_of(&self.screen_of(&self.word))
    }
    /// `b` is about the word being typed and changes it: a live conversion, a completion, a typo fix. Not a next word
    /// (after a Thai run: the run with a word added, labelled with the word alone), not a row that would leave the word
    /// as it is, and not a completion of a word that is already whole (`typed_is_word`: `the` with `there` up, Space
    /// ends `the`).
    fn finishes_word(&self, b: &BubbleItem) -> bool {
        let screen = self.screen_of(&self.word);
        match &b.kind {
            BubbleKind::Live { typed, prev, .. } => self.live_current(typed, *prev),
            BubbleKind::Complete { typed, insert } => *typed == self.word && *insert != screen && !self.typed_is_word(&screen, insert, &b.label)
                && !insert.strip_suffix(b.label.as_str()).is_some_and(|run| !b.label.is_empty() && (run == en_to_th(typed) || run == typed)),
            BubbleKind::Typo { word } => *word != screen,
            _ => false,
        }
    }
    /// The part of `screen` a completion row finishes is already a word its completer knows. A Thai row keeps the head
    /// of the run (`insert` is the head, then `label`), so the part is what follows the head. The completer's list, not
    /// the segmenting dictionary, which also holds fragments (`ภาษ`).
    fn typed_is_word(&self, screen: &str, insert: &str, label: &str) -> bool {
        let head = insert.strip_suffix(label).unwrap_or("");
        let part = screen.strip_prefix(head).unwrap_or(screen);
        let comp = if lang_of(label) == InputLang::Thai { &self.thai_comp } else { &self.en_comp };
        !part.is_empty() && comp.as_ref().is_some_and(|c| c.has(part))
    }
    /// Tell the bubble whether Space applies its highlighted option (`Action::SpaceKey`), when that changed.
    fn space_hint(&mut self, acts: &mut Vec<Action>) {
        // a new bubble (or none) starts with the plain keycap
        if acts.iter().any(|a| matches!(a, Action::ShowBubble(_) | Action::HideBubble)) { self.space_hint = false }
        let on = self.space_applies();
        if on != self.space_hint { self.space_hint = on; acts.push(Action::SpaceKey(on)) }
    }
    /// The keys are in the bubble (`Rail`).
    fn in_rail(&self) -> bool { self.rail != Rail::Out }
    /// Up while the bubble can be entered; every arrow and Enter once in it.
    fn is_arrow_key(&self, k: &Key) -> bool {
        (self.opts.pick_arrows && *k == Key::Arrow(Arrow::Up)) || (self.in_rail() && matches!(k, Key::Arrow(_) | Key::Boundary(Boundary::Enter)))
    }
    /// Ctrl+1..3 applies a row: the setting is on and there is a bubble to pick from.
    fn picks_rows(&self) -> bool { self.opts.pick_ctrl && self.bubble_visible() }
    /// Space applies the highlighted row: with `AcceptKeys::TabOrSpace`, and only when that row is a live conversion.
    /// With `TabKey::SpaceApplies`, also any option that finishes the word being typed (`space_applies`).
    fn space_accepts(&self) -> bool {
        !self.live_undone() && self.space_applies() || self.opts.accept == AcceptKeys::TabOrSpace && !self.live_undone()
            && matches!(self.bubble.get(self.sel.idx), Some(BubbleItem { kind: BubbleKind::Live { typed, prev, .. }, .. }) if self.live_current(typed, *prev))
    }
    /// A live row still matches the text on screen: the buffer it was offered for, and the `prev` words before it.
    fn live_current(&self, typed: &str, prev: usize) -> bool { self.word == typed && self.line.len() >= prev }
    /// Tab is held, and may still open the ⌃⌥R rows.
    fn tab_down(&self) -> bool { matches!(self.tab, TabChord::Armed | TabChord::Held) }
    /// Take the hold indicator down, if it is up.
    fn hold_off(&mut self) -> Option<Action> { std::mem::take(&mut self.hold_up).then_some(Action::Hold(None)) }
    /// Focus change, mouse click, secure field, layout change, any non-bubble key during a rewrite: forget everything.
    pub fn reset(&mut self) -> Vec<Action> {
        let hold = self.hold_off();
        let mut a = self.reset_inner(); a.splice(0..0, hold); a
    }
    fn reset_inner(&mut self) -> Vec<Action> {
        if !self.off { self.settle(); self.learn_line(); }
        self.rank.close();
        self.line_learned = false;
        // a Tab cycle ends with its option left in the text: the caret may have moved, so it cannot be put back
        self.cycle = None;
        self.word.clear(); self.tab_pending = false; self.tab = TabChord::Up; self.rail = Rail::Out; self.space_hint = false; self.hushed = false; self.capturing = None; self.line.clear(); self.line_start = 0; self.live_streak = 0; self.live = false;
        self.last_key = None; self.comp_muted = false;
        self.pred_shown = None;
        self.shown.clear();
        if self.bubble.is_empty() { vec![] } else { self.bubble.clear(); vec![Action::HideBubble] }
    }
    fn decisions(&self, last: &str) -> Vec<TokenDecision> {
        let start = self.line.len().saturating_sub(self.opts.context_words).max(self.line_start.min(self.line.len()));
        let mut toks: Vec<&str> = self.line[start..].iter().filter(|c| !c.rev).map(|c| c.typed.as_str()).collect(); toks.push(last);
        self.det.decide_line(&toks)
    }
    /// Personal flip probability for `last` given the line context, plus its decisions (for feedback); 0 for a word
    /// that stays English (`keeps_english`).
    pub fn prob(&self, last: &str) -> (f64, Vec<TokenDecision>) {
        let ds = self.decisions(last);
        let p = if self.keeps_english(last) { 0.0 } else { *self.personal.line_probs(&ds).last().unwrap_or(&0.0) };
        (p, ds)
    }
    /// English with no Thai reading (`English::only`), unless the user taught it as Thai.
    fn keeps_english(&self, typed: &str) -> bool {
        self.english.only(typed, &self.det, self.en_comp.as_ref()) && !self.personal.taught(typed)
    }
    /// What completion and spelling rows in `lang` are ranked by: `prev` (the word before, when it is in `lang`), the
    /// corpus pairs, the user's words and the slips.
    pub(crate) fn context<'a>(&'a self, prev: Option<&'a str>, lang: InputLang) -> Context<'a> {
        let bigrams = match lang { InputLang::Thai => self.thai_bigrams.as_ref(), InputLang::Latin => self.en_bigrams.as_ref() };
        let unknown = Some(match lang { InputLang::Thai => &self.det.thai, InputLang::Latin => &self.det.english });
        Context { prev: prev.filter(|p| lang_of(p) == lang), bigrams, memory: self.opts.learn_words.then_some(&*self.words), slips: self.opts.slips, unknown }
    }
    /// English spelling suggestions for a finished word (`ths` -> this) the spell checker flags: its guesses and, with
    /// slips, the words one slip away, ranked by the completion model after `prev`. Punctuation around the word is kept.
    /// `before`: the text in front of `typed` on the line.
    pub(crate) fn en_items(&self, before: &str, typed: &str, prev: Option<&str>) -> Vec<BubbleItem> {
        let Some(sp) = &self.speller else { return vec![] };
        if !self.opts.typo_suggestions { return vec![] }
        let core = typed.trim_matches(|c: char| !c.is_ascii_alphabetic());
        if core.len() < 2 || !core.chars().all(|c| c.is_ascii_alphabetic() || c == '\'') { return vec![] }
        let at = typed.find(core).unwrap_or(0);
        let (pre, post) = (&typed[..at], &typed[at + core.len()..]);
        let Some(guesses) = sp.guesses(&format!("{before}{pre}"), core) else { return vec![] };
        let fixes = match (self.opts.slips, &self.en_comp) {
            (Some(_), Some(comp)) => comp.correct(core, 3, self.context(prev, InputLang::Latin), &guesses),
            _ => guesses.into_iter().filter(|g| g != core).take(3).collect(),
        };
        fixes.into_iter().map(|g| { let word = format!("{pre}{g}{post}"); BubbleItem { label: word.clone(), kind: BubbleKind::Typo { word } } }).collect()
    }
    /// Thai typo fixes for a word the corrector does not know: its suggestions and, with slips, the words one slip
    /// away, ranked by the completion model after `prev`. A word it knows gets at most its normalised spelling.
    pub(crate) fn typo_items(&self, thai: &str, prev: Option<&str>) -> Vec<BubbleItem> {
        let Some(c) = &self.corrector else { return vec![] };
        if !self.opts.typo_suggestions { return vec![] }
        let r = c.suggest(thai, TYPO_GUESSES, &self.det.thai);
        if r.in_dict && r.apply.is_none() { return vec![] }
        let item = |w: String| BubbleItem { label: w.clone(), kind: BubbleKind::Typo { word: w } };
        if let (false, Some(_), Some(comp)) = (r.in_dict, self.opts.slips, &self.thai_comp) {
            let guesses: Vec<String> = r.suggestions.iter().map(|s| s.word.clone()).collect();
            let fixes = comp.correct(&r.normalized, 3, self.context(prev, InputLang::Thai), &guesses);
            if !fixes.is_empty() { return fixes.into_iter().filter(|w| w != thai).map(item).collect() }
        }
        let mut out: Vec<BubbleItem> = r.apply.iter().filter(|a| a.as_str() != thai).cloned().map(item).collect();
        for s in r.suggestions { if out.len() >= 3 { break } if !out.iter().any(|o| o.label == s.word) { out.push(item(s.word)) } }
        out
    }
    pub fn live_visible(&self) -> bool { self.live && self.bubble_visible() }
    /// Display-only: show these items with the source their kind implies and no score. This row can never be gated;
    /// a producer with a score returns candidates and calls `show_candidates` instead.
    fn show(&mut self, items: Vec<BubbleItem>, acts: &mut Vec<Action>) {
        let rows = items.into_iter().map(|item| { let src = src_of_kind(&item.kind); Candidate::bare(item, src) }).collect();
        self.show_candidates(rows, acts)
    }
    /// The rows the bubble would show, sorted as drawn, gated as configured, logged as shown, then mapped back to the
    /// apply instructions. The one choke point: every ShowBubble / HideBubble goes through here. The gate runs after
    /// the display sort and before `self.bubble` and the rank offer, so `Pick.i`, the digits, Tab and clicks address
    /// the shown vector.
    fn show_candidates(&mut self, mut items: Vec<Candidate>, acts: &mut Vec<Action>) {
        // A held Tab can only commit the offer it started on. An async
        // replacement or dismissal consumes the chord, including its release.
        #[cfg(target_os = "macos")]
        if self.tab == TabChord::Armed { self.tab = TabChord::Spent; }
        self.fixing = false;
        // new rows end a Tab cycle with the typed text back (its own paths end it first: this is a safety net)
        self.cycle_restore(acts);
        // new rows start with the keys outside (the UI resets on Show / Hide)
        self.rail = Rail::Out;
        // Esc took the bubble down: until the next key, nothing brings rows back up
        if self.hushed { items.clear() }
        // grouped as drawn, so a row's index is its place on screen for Tab, the digits and clicks; a conversion rated
        // down goes after everything
        // the swap of a whole selection is a guess the detector did not make: it ranks with the typo fixes, in the
        // order `selection_rows` put them
        items.sort_by_key(|c| if c.item.rated_word().is_some_and(|w| self.rated_down(w)) { 3 } else { match (&c.item.kind, c.item.reason()) { (BubbleKind::Rewrite(RewriteRow::Swap(..)), _) => 1, (_, Some(Reason::Layout(_))) => 0, (_, Some(Reason::Typo)) => 1, (_, None) => 2 } });
        // the offer is about the rows before the gate (a suppressed set still names the word it was for)
        let ctx = self.opts.learn_words.then(|| { let all: Vec<BubbleItem> = items.iter().map(|c| c.item.clone()).collect(); self.offer_ctx(&all) });
        let offered = items.len();
        let kept = crate::candidate::gate(items, &self.opts.floors);
        let rows: Vec<BubbleItem> = kept.iter().map(|c| c.item.clone()).collect();
        // what this bubble offered, for the rank log: the rows of one word are one offer, and the index a row is
        // applied by is its place here
        if let Some(ctx) = ctx {
            if kept.is_empty() && offered > 0 { self.rank.suppressed(ctx, offered.min(u8::MAX as usize) as u8) }
            else { self.rank.offer(ctx, kept.iter().map(rank_row).collect()) }
        }
        self.live = matches!(rows.first(), Some(BubbleItem { kind: BubbleKind::Live { .. }, .. }));
        let act = if rows.is_empty() {
            self.phrase = 0;
            self.shown.clear();
            if self.bubble.is_empty() {
                // an earlier ShowBubble queued in this key must not outlive the empty decision, and an earlier
                // HideBubble must stay: the rows on screen before this key are still up until it reaches the UI
                // (Backspace hides, then the refreshed completions are all gated out: dropping the Hide left them up)
                acts.retain(|a| !matches!(a, Action::ShowBubble(_)));
                return
            }
            self.bubble.clear(); Action::HideBubble
        } else {
            self.sel = Selection::new(rows.len()); self.bubble = rows.clone(); self.shown = kept; self.badge_up = false; Action::ShowBubble(rows)
        };
        // one bubble update per key (the live row and the completions under it are worked out one after the other)
        acts.retain(|a| !matches!(a, Action::ShowBubble(_) | Action::HideBubble));
        acts.push(act);
    }
    /// The conversion of `typed` was rated down (`offer_last`).
    fn rated_down(&self, typed: &str) -> bool { normalize_word(typed).is_some_and(|k| self.offer_last.contains(&k)) }
    fn feedback(&mut self, typed: &str, kind: Feedback) {
        let ds = self.decisions(typed); let i = ds.len() - 1; self.personal.feedback(&ds, i, kind); self.events_since_save += 1;
    }

    pub fn on_key(&mut self, k: Key) -> Outcome {
        if self.off { return Outcome::pass() }
        let mut o = self.on_key_inner(k);
        // the held Tab let go (released, rolled into a key, Tab+R / Tab+digit): its indicator goes first
        if !self.tab_down() { o.actions.splice(0..0, self.hold_off()); }
        // after inserting text, switch the OS input source to match it (Thai after a conversion, Latin after an undo);
        // never for an option a Tab cycle only put in the text, nor for putting the typed text back
        let quiet = std::mem::take(&mut self.quiet);
        if self.opts.switch_input && self.cycle.is_none() && !quiet {
            if let Some(Action::Replace { insert, .. }) = o.actions.iter().rev().find(|a| matches!(a, Action::Replace { .. })) {
                if let Some(l) = layout_of(insert) { o.actions.push(Action::SwitchInput(l)); }
            }
        }
        // the line may have changed: ask the predictor for the word that follows it now, so its answer is in hand by the
        // pause that shows the next-word rows (the model answers from its own thread, a tick later)
        self.ask_next_word();
        self.space_hint(&mut o.actions);
        o
    }
    fn on_key_inner(&mut self, k: Key) -> Outcome {
        if let Key::Hotkey(Hotkey::TogglePause) = k { self.paused = !self.paused; let mut a = self.reset(); a.extend(self.hide_badge()); return Outcome { swallow: true, actions: a } }
        if self.paused { return Outcome::pass() }
        // a key brings the bubble back after Esc (Esc itself, and a Tab coming up, do not)
        if !matches!(k, Key::Esc | Key::TabUp) { self.hushed = false }
        if let Some(o) = self.cycle.is_some().then(|| self.cycle_key(&k)).flatten() { return o }
        if self.in_rail() && !self.is_bubble_key(&k) && !matches!(k, Key::Hotkey(_) | Key::TabUp) {
            // any other key leaves the bubble and is handled as usual
            self.rail = Rail::Out; let mut o = self.on_key_inner(k); o.actions.insert(0, Action::Focus(Rail::Out)); return o
        }
        if let Some(o) = self.tab_chord(&k) { return o }
        let k = match k { Key::PickRow(i) if self.picks_rows() => return self.pick_with(How::Digit, i), Key::PickRow(_) => Key::Nav, k => k };
        if self.rewriting() && !self.rewrite_keeps(&k) { let mut a = self.reset(); let mut o = self.on_key_inner(k); a.append(&mut o.actions); o.actions = a; return o }
        match k {
            Key::Char(c) => {
                self.tab_pending = false;
                self.resume_glued();
                // a new word starts: the bubble was about the previous word and can no longer be applied
                let mut a = vec![]; if self.word.is_empty() { self.settle(); self.show(vec![], &mut a); self.live_streak = 0; }
                // a Guess or the Ctrl+Opt+R rows were made for the word as it was
                else if !matches!(self.bubble.first(), None | Some(BubbleItem { kind: BubbleKind::Live { .. } | BubbleKind::Complete { .. }, .. })) { self.show(vec![], &mut a); }
                let up = self.completions_up();
                self.word.push(c); self.last_key = Some(Instant::now());
                self.live_update(&mut a);
                self.update_completions(false, &up, &mut a);
                Outcome { swallow: false, actions: a }
            }
            Key::Tab => self.plain_tab(),
            Key::TabUp => Outcome::pass(),
            Key::SelectPrev | Key::SelectNext => if self.bubble_visible() {
                let i = if k == Key::SelectNext { self.sel.next() } else { self.sel.prev() };
                Outcome { swallow: true, actions: vec![Action::Select(i)] }
            } else { Outcome { swallow: false, actions: self.reset() } },
            Key::Esc => if self.bubble_visible() { let mut a = vec![]; self.dismiss(&mut a); Outcome { swallow: true, actions: a } }
                else { Outcome { swallow: false, actions: self.reset() } },
            Key::Backspace => { self.tab_pending = false; self.last_key = Some(Instant::now()); self.on_backspace() }
            Key::WordDelete => self.on_word_delete(),
            // Cmd+Backspace deletes the whole line: nothing of it is left to offer
            Key::LineDelete => { self.tab_pending = false; Outcome { swallow: false, actions: self.reset() } }
            Key::Nav | Key::PickRow(_) => { self.tab_pending = false; Outcome { swallow: false, actions: self.reset() } }
            // `AcceptKeys::TabOrSpace` over a live conversion, or `TabKey::SpaceApplies` over an option for the word
            Key::Boundary(Boundary::Space) if self.space_accepts() => {
                self.pick = How::Space;
                let auto = self.space_is_auto(); let n = self.line.len();
                let o = self.accept_rolled(k);
                // the glued conversion the Space committed (a row that changed nothing commits none)
                if auto && self.line.len() > n { if let Some(c) = self.line.last_mut() { c.auto = c.converted.is_some() } }
                o
            }
            Key::Arrow(a) => self.on_arrow(a),
            // Enter in the bubble applies the selection, like Tab
            // Space applies the option a Tab tap highlighted (`TabKey::cycles`)
            Key::Boundary(Boundary::Space) if self.rail == Rail::Tab && self.bubble_visible() => self.space_confirms(),
            Key::TabBack if self.rail == Rail::Tab && self.bubble_visible() => Outcome { swallow: true, actions: vec![Action::Select(self.sel.prev())] },
            Key::TabBack => { self.tab_pending = false; Outcome { swallow: false, actions: self.reset() } }
            Key::Boundary(Boundary::Enter) if (self.fixing || self.in_rail()) && self.bubble_visible() => {
                let mut o = self.on_hotkey(Hotkey::Accept(self.sel.idx)); o.swallow = true; o
            }
            Key::Boundary(Boundary::Enter) => self.on_enter(),
            Key::Boundary(b) => self.on_boundary(b),
            Key::Hotkey(h) => self.on_hotkey(h),
        }
    }
    /// Arrow-key picking (see `Options::pick_arrows`); outside the bubble an arrow is navigation.
    fn on_arrow(&mut self, a: Arrow) -> Outcome {
        if !self.bubble_visible() || !self.is_arrow_key(&Key::Arrow(a)) { return self.on_key_inner(Key::Nav) }
        let acts = match (self.in_rail(), a) {
            (false, _) => { self.rail = Rail::Arrows; vec![Action::Focus(Rail::Arrows)] }
            (true, Arrow::Up) => return self.pick_with(How::Arrow, self.sel.idx),
            (true, Arrow::Left) => vec![Action::Select(self.sel.prev())],
            (true, Arrow::Right) => vec![Action::Select(self.sel.next())],
            (true, Arrow::Down) => { self.rail = Rail::Out; vec![Action::Focus(Rail::Out)] }
        };
        Outcome { swallow: true, actions: acts }
    }
    fn rewrite_chord(&self) -> bool {
        self.tab_down() && self.tab_at.is_some_and(|t| t.elapsed() >= TAB_CHORD_MIN)
    }
    /// The keys of a held Tab (see `TabChord`); None for keys handled as usual.
    fn tab_chord(&mut self, k: &Key) -> Option<Outcome> {
        let swallowed = Outcome { swallow: true, actions: vec![] };
        Some(match (self.tab, k) {
            (TabChord::Up, Key::Tab) if self.bubble_visible() => { self.tab = TabChord::Armed; self.tab_at = Some(Instant::now()); self.tab_pending = false; swallowed }
            (TabChord::Up, Key::Tab) => { self.tab = TabChord::Held; self.tab_at = Some(Instant::now()); swallowed }
            (TabChord::Up, _) => return None,
            (_, Key::Tab) => swallowed,
            (TabChord::Armed | TabChord::Held, Key::Char('r' | 'R')) if self.rewrite_chord() => {
                // still Spent afterwards (starting a rewrite lets Tab go): repeats and the release type nothing
                self.tab = TabChord::Spent; let mut o = self.on_key_inner(Key::Hotkey(Hotkey::Rewrite)); self.tab = TabChord::Spent; o.swallow = true; o
            }
            (TabChord::Held, Key::TabUp) => { self.tab = TabChord::Up; self.release_tab() }
            // typed on before Tab came up: the Tab goes first, then the key
            (TabChord::Held, Key::Char(_) | Key::Boundary(_)) => { self.tab = TabChord::Up; self.release_tab_before(k.clone()) }
            (TabChord::Held, _) => { self.tab = TabChord::Up; let mut o = self.release_tab(); let p = self.on_key_inner(k.clone()); o.actions.extend(p.actions); o.swallow = p.swallow; o }
            (TabChord::Armed, Key::TabUp) if self.opts.tab_key.cycles() => { self.tab = TabChord::Up; self.tab_cycle() }
            (TabChord::Armed, Key::TabUp) => { self.tab = TabChord::Up; self.pick_with(How::Tab, self.sel.idx) }
            (TabChord::Spent, Key::TabUp) => { self.tab = TabChord::Up; swallowed }
            // a digit is never typed while Tab is down; past the last row it does nothing
            (_, Key::Char(d @ '1'..='3')) => { self.tab = TabChord::Spent; self.pick_with(How::Digit, *d as usize - '1' as usize) }
            // bubble controls work as usual: the release applies whatever is then selected, if the bubble is still up
            (_, Key::SelectPrev | Key::SelectNext | Key::Esc | Key::Hotkey(_)) => return None,
            // with `TabKey::cycles` the rolled Tab is a tap (it highlights), then the key goes as usual: Space applies the
            // highlighted option, a letter leaves the bubble and is typed
            (TabChord::Armed, Key::Char(_) | Key::Boundary(_)) if self.opts.tab_key.cycles() => {
                self.tab = TabChord::Up; let mut o = self.tab_cycle(); let p = self.on_key_inner(k.clone()); o.actions.extend(p.actions); o.swallow = p.swallow; o
            }
            (TabChord::Armed, Key::Char(_) | Key::Boundary(_)) => { self.tab = TabChord::Up; self.pick = How::Tab; self.accept_rolled(k.clone()) }
            // caret moves and deletions drop the held Tab: the bubble no longer matches the text
            _ => { self.tab = TabChord::Up; return None }
        })
    }
    /// A Tab tap over the bubble with `TabKey::cycles`: the first moves the keys into the bubble on the highlighted
    /// option, each further tap highlights the next (wrapping). Nothing is applied: Space, Enter or Up does that. Where
    /// Space already applied the highlighted option (`space_applies`), the first tap moves on to the next one.
    fn tab_cycle(&mut self) -> Outcome {
        if !self.bubble_visible() { return Outcome { swallow: true, actions: vec![] } }
        let mut a = vec![];
        if self.opts.tab_key == TabKey::Cycle && self.rail == Rail::Out {
            if self.cycle.is_none() { self.cycle = self.cycle_start() }
            if self.cycle.is_some() { self.cycle_step(true, &mut a); return Outcome { swallow: true, actions: a } }
            // nothing here can go in the text (the ⌃⌥R rows): highlight, as `TabKey::Highlight`
        }
        if self.rail == Rail::Tab { a.push(Action::Select(self.sel.next())) } else {
            let skip = self.space_applies() && self.sel.len > 1;
            self.rail = Rail::Tab; a.push(Action::Focus(Rail::Tab));
            if skip { a.push(Action::Select(self.sel.next())) }
        }
        Outcome { swallow: true, actions: a }
    }
    // ---------- Tab cycle (`TabKey::Cycle`, docs/tab-cycle.md) ----------
    /// The edit applying `b` makes: the text it replaces, ending at the caret, and the text it puts there. The same
    /// text the row's accept path computes (`on_hotkey`); None when that path would turn the row down, or it changes
    /// nothing.
    fn row_edit(&self, b: &BubbleItem) -> Option<(String, String)> {
        let (old, new) = match &b.kind {
            BubbleKind::Live { typed, thai, prev } => {
                if !self.live_current(typed, *prev) { return None }
                let start = self.line.len() - prev;
                let (mut old, mut ins) = (String::new(), String::new());
                for c in &self.line[start..] { old += c.shown(); old += &c.after(); ins += &c.typed; ins += &c.after(); }
                (old + &self.screen_of(typed), ins + thai)
            }
            BubbleKind::Complete { typed, insert } => { if self.word != *typed { return None } (self.screen_of(typed), insert.clone()) }
            BubbleKind::Typo { word } => if !self.word.is_empty() { (self.screen_of(&self.word), word.clone()) } else {
                let (shown, c) = self.last_on_screen()?; (shown, format!("{word}{}", c.after()))
            },
            // as `Hotkey::ForceConvert`
            BubbleKind::Convert { .. } => if !self.word.is_empty() {
                let t = &self.word; if self.thai_active { (en_to_th(t), t.clone()) } else { (t.clone(), en_to_th(t)) }
            } else {
                let (shown, c) = self.last_on_screen()?; if c.converted.is_some() { return None }
                let target = if c.rev { self.rev_target(&c.typed) } else { en_to_th(&c.typed) };
                (shown, format!("{target}{}", c.after()))
            },
            // as `Hotkey::Undo`
            BubbleKind::UndoConversion => {
                let (shown, c) = self.last_on_screen()?; if c.converted.is_none() { return None }
                if c.with_prev > 0 && self.line.len() > c.with_prev {
                    let start = self.line.len() - 1 - c.with_prev;
                    let (mut old, mut ins) = (String::new(), String::new());
                    for pc in &self.line[start..self.line.len() - 1] { old += pc.shown(); old += &pc.after(); ins += &pc.orig; ins += &pc.after(); }
                    (format!("{old}{shown}"), format!("{ins}{}{}", c.orig, c.after()))
                } else { (shown, format!("{}{}", c.orig, c.after())) }
            }
            // as `flip_prev`
            BubbleKind::ConvertPrev { k } => {
                if !self.word.is_empty() || self.line.len() < k + 1 { return None }
                let (mut old, mut ins) = (String::new(), String::new());
                for c in &self.line[self.line.len() - 1 - k..] {
                    if c.converted.is_some() || !c.rev { return None }
                    old += &c.orig; old += &c.after(); ins += &c.typed; ins += &c.after();
                }
                (old, ins)
            }
            // as `apply_guess`
            BubbleKind::Guess { k, typed, targets } => {
                if self.word != typed.as_deref().unwrap_or("") || self.line.len() < *k { return None }
                let start = self.line.len() - k;
                if self.line[start..].iter().any(|c| c.converted.is_some()) { return None }
                let (mut old, mut ins) = (String::new(), String::new());
                for (c, t) in self.line[start..].iter().zip(targets) { old += &c.orig; old += &c.after(); ins += t; ins += &c.after(); }
                if let Some(t) = typed { old += &self.screen_of(t); ins += targets.get(*k)?; }
                (old, ins)
            }
            // as `apply_real_word`
            BubbleKind::RealWord { back, typed, word } => {
                let n = self.line.len();
                if !self.word.is_empty() || n < back + 1 || n - 1 - back < self.line_start { return None }
                let j = n - 1 - back;
                if !self.line[j].as_typed() || self.line[j].rev || self.line[j].orig != *typed { return None }
                if self.line[j + 1..].iter().any(|c| c.rev || !c.as_typed()) { return None }
                let (mut old, mut ins) = (String::new(), String::new());
                for (i, c) in self.line[j..].iter().enumerate() {
                    old += c.shown(); old += &c.after();
                    ins += if i == 0 { word.as_str() } else { c.shown() }; ins += &c.after();
                }
                (old, ins)
            }
            BubbleKind::Rewrite(_) => return None,
        };
        (old != new).then_some((old, new))
    }
    /// A cycle over the bubble's rows, or None when no row can be put in the text. Every edit must reach back over the
    /// same text before the caret; one that does not is skipped.
    fn cycle_start(&self) -> Option<Cycle> {
        let mut edits: Vec<Option<(String, String)>> = self.bubble.iter().map(|b| self.row_edit(b)).collect();
        let window = edits.iter().flatten().map(|(old, _)| old).max_by_key(|old| old.len())?.clone();
        for e in &mut edits { if e.as_ref().is_some_and(|(old, _)| !window.ends_with(old.as_str())) { *e = None } }
        Some(Cycle { edits, window, at: None })
    }
    /// Tab (`fwd`) or Shift+Tab while cycling.
    fn cycle_step(&mut self, fwd: bool, acts: &mut Vec<Action>) {
        if let Some(to) = self.cycle.as_ref().map(|c| c.step(fwd)) { self.cycle_go(to, acts) }
    }
    /// Put row `to` (None: the typed text) in the text, in one edit from what is there now.
    fn cycle_go(&mut self, to: Option<usize>, acts: &mut Vec<Action>) {
        let Some(c) = &self.cycle else { return };
        let (now, next) = (c.tail(c.at), c.tail(to));
        if now != next { acts.push(self.replace(&now, &next, None)) }
        if let Some(c) = &mut self.cycle { c.at = to }
        self.sel.idx = to.unwrap_or(0);
        acts.push(Action::Select(self.sel.idx));
        acts.push(Action::Cycle(to.map(|i| (i, self.bubble.len()))));
    }
    /// End the cycle with the typed text back on screen.
    fn cycle_restore(&mut self, acts: &mut Vec<Action>) {
        let Some(c) = self.cycle.take() else { return };
        let now = c.tail(c.at);
        if now != c.window { acts.push(self.replace(&now, &c.window, None)); self.quiet = true }
        acts.push(Action::Cycle(None));
    }
    /// A key while cycling; None for the keys the usual paths handle (Tab itself, a held Tab's keys, a picked row).
    fn cycle_key(&mut self, k: &Key) -> Option<Outcome> {
        // a held Tab's release, repeats and rolled keys: `tab_chord` (a rolled key comes back here once Tab is up)
        if self.tab != TabChord::Up && matches!(k, Key::Tab | Key::TabUp | Key::Char(_) | Key::Boundary(_)) { return None }
        let mut a = vec![];
        match k {
            Key::Tab | Key::TabUp | Key::Hotkey(Hotkey::Accept(_)) => return None,
            Key::PickRow(_) if self.picks_rows() => return None,
            Key::TabBack | Key::SelectPrev => self.cycle_step(false, &mut a),
            Key::SelectNext => self.cycle_step(true, &mut a),
            Key::Esc | Key::Hotkey(Hotkey::Undo | Hotkey::Dismiss) => { self.cycle_restore(&mut a); self.dismiss(&mut a) }
            // re-sorting the rows under the cycle would change what the next Tab puts in
            Key::Hotkey(Hotkey::Rate(..)) => {}
            _ => return Some(self.cycle_commit(Some(k.clone()))),
        }
        Some(Outcome { swallow: true, actions: a })
    }
    /// Keep what the cycle put in the text, then handle `k` as usual. The row is applied through its accept path, as a
    /// Tab tap would have applied it (learning, the rank log, Undo, the input source). That apply's edit is already on
    /// screen, so only what it adds beyond it is typed: a key that types is typed after the option, in its layout
    /// (`accept_rolled`). Should the apply measure from other text, the typed text is put back first so it applies to
    /// what it expects.
    fn cycle_commit(&mut self, k: Option<Key>) -> Outcome {
        let Some(c) = self.cycle.take() else { return k.map_or(Outcome { swallow: true, actions: vec![] }, |k| self.on_key_inner(k)) };
        let mut acts = vec![Action::Cycle(None)];
        let Some((i, (old, new))) = c.at.and_then(|i| Some((i, c.edits.get(i)?.clone()?))) else {
            // the typed text is on screen: the cycle just ends. Tabbing back to it turned the options down, so Space or
            // Enter must not apply one now (`AcceptKeys::TabOrSpace` over a live row)
            if matches!(k, Some(Key::Boundary(_))) { self.show(vec![], &mut acts) }
            let mut o = k.map_or(Outcome { swallow: true, actions: vec![] }, |k| self.on_key_inner(k));
            acts.append(&mut o.actions); o.actions = acts; return o
        };
        let Action::Replace { delete: d0, insert: s0, .. } = self.replace(&old, &new, None) else { unreachable!() };
        self.sel.idx = i;
        if self.pick == How::Other { self.pick = How::Tab }
        let switch = layout_of(&new).filter(|_| self.opts.switch_input);
        let typed = k.clone();
        let mut o = match k {
            Some(k @ (Key::Char(_) | Key::Boundary(_))) => self.accept_rolled(k),
            Some(k) => {
                let mut o = self.accept_held(i);
                if let Some(l) = switch { self.set_thai_active(l == InputLang::Thai) }
                let p = self.on_key_inner(k); o.actions.extend(p.actions); o.swallow = p.swallow; o
            }
            None => self.accept_held(i),
        };
        let at = o.actions.iter().position(|a| matches!(a, Action::Replace { .. }));
        let done = match at.map(|j| &mut o.actions[j]) {
            Some(Action::Replace { delete, insert, then }) if *delete == d0 && insert.starts_with(s0.as_str()) => {
                *delete = 0; insert.drain(..s0.len());
                // `on_key` switches by the last edit's text, which may now type nothing: the option decides
                let quiet = layout_of(insert).is_none(); let empty = insert.is_empty() && then.is_none();
                let j = at.unwrap();
                if quiet { if let Some(l) = switch { o.actions.insert(j + 1, Action::SwitchInput(l)) } }
                if empty { o.actions.remove(j); }
                true
            }
            _ => false,
        };
        if !done {
            acts.push(self.replace(&c.tail(Some(i)), &c.window, None));
            // a key the apply let through would land before the edits: type it after them
            if !o.swallow {
                match typed { Some(Key::Char(ch)) => o.actions.push(Action::Replace { delete: 0, insert: self.screen_of(&ch.to_string()), then: None }),
                    Some(Key::Boundary(b)) => o.actions.push(Action::Replace { delete: 0, insert: String::new(), then: Some(b) }), _ => {} }
                o.swallow = matches!(typed, Some(Key::Char(_) | Key::Boundary(_)) | None) || o.swallow;
            }
        }
        acts.append(&mut o.actions); o.actions = acts; o
    }
    /// A row picked while cycling: put it in (if it is not already) and keep it. A row Tab cannot put in is applied
    /// to the typed text, put back first.
    fn cycle_pick(&mut self, i: usize) -> Outcome {
        let mut a = vec![];
        let mut o = if self.cycle.as_ref().is_some_and(|c| c.edits.get(i).is_some_and(Option::is_some)) {
            self.cycle_go(Some(i), &mut a); self.cycle_commit(None)
        } else {
            self.cycle_restore(&mut a); self.quiet = false; self.on_hotkey(Hotkey::Accept(i))
        };
        a.append(&mut o.actions); o.actions = a; o.swallow = true; o
    }
    /// Space over the option a Tab tap highlighted: apply it. Mid-word (a live row, a completion, a typo fix of the word
    /// being typed) the word is finished, so the space is typed after it, as if Space had ended the word; anything else
    /// (a word already followed by its space, a next word, the ⌃⌥R rows) is only applied.
    fn space_confirms(&mut self) -> Outcome {
        self.rail = Rail::Out;
        if !self.word.is_empty() && !self.rewriting() { self.pick = How::Space; return self.accept_rolled(Key::Boundary(Boundary::Space)) }
        self.pick_with(How::Space, self.sel.idx)
    }
    /// Tab as it always was: a boundary for the word, and a second Tab in a row runs Guess.
    fn plain_tab(&mut self) -> Outcome {
        if let Some(item) = self.tab_pending.then(|| self.guess()).flatten() {
            // second Tab in a row: show the proposal (a third Tab applies it); with nothing to propose it is a tab
            self.tab_pending = false;
            let mut a = vec![]; self.show(vec![item], &mut a);
            return Outcome { swallow: true, actions: a }
        }
        let o = self.on_boundary(Boundary::Tab);
        self.tab_pending = true;
        o
    }
    /// A held Tab came up without R: handle it as a plain Tab, and type it if it would have passed through.
    fn release_tab(&mut self) -> Outcome {
        let mut o = self.plain_tab();
        if !o.swallow { o.actions.push(Action::Replace { delete: 0, insert: String::new(), then: Some(Boundary::Tab) }); o.swallow = true; }
        o
    }
    /// `k` came while Tab was held: type the Tab, then `k` (injected too, so it cannot land before the Tab).
    fn release_tab_before(&mut self, k: Key) -> Outcome {
        let mut o = self.release_tab();
        let p = self.on_key_inner(k.clone());
        o.actions.extend(p.actions);
        if !p.swallow {
            match k { Key::Char(c) => o.actions.push(Action::Replace { delete: 0, insert: self.screen_of(&c.to_string()), then: None }),
                Key::Boundary(b) => o.actions.push(Action::Replace { delete: 0, insert: String::new(), then: Some(b) }), _ => unreachable!() }
        }
        o
    }
    fn accept_held(&mut self, i: usize) -> Outcome { let mut o = self.on_hotkey(Hotkey::Accept(i)); o.swallow = true; o }
    /// Apply row `i`, remembering which key did it (the log's `rank::How`: `Hotkey::Accept` cannot tell a click from a
    /// number, and a reflex Tab from a deliberate pick).
    fn pick_with(&mut self, how: How, i: usize) -> Outcome { self.pick = how; self.accept_held(i) }
    /// A key typed before the held Tab came up (fast typing rolls Tab into the next key): the Tab counts as released
    /// first. The key is folded into the replacement instead of passing through, which would put it on screen before
    /// the injected text. Space accepting a live row (`AcceptKeys::TabOrSpace`) goes the same way.
    fn accept_rolled(&mut self, k: Key) -> Outcome {
        let mut acts = self.accept_held(self.sel.idx).actions;
        let mut o;
        if let Some(Action::Replace { insert, then, .. }) = acts.iter_mut().rev().find(|a| matches!(a, Action::Replace { .. })) {
            // the key arrives in the layout the replacement switches to
            if let Some(l) = layout_of(insert).filter(|_| self.opts.switch_input) { self.set_thai_active(l == InputLang::Thai) }
            o = self.on_key_inner(k.clone());
            if !o.swallow {
                match k { Key::Boundary(b) => *then = Some(b), Key::Char(c) => insert.push_str(&self.screen_of(&c.to_string())), _ => unreachable!() }
                o.swallow = true;
            }
        } else { o = self.on_key_inner(k) }
        acts.append(&mut o.actions); o.actions = acts; o
    }
    /// Re-score the current word buffer (with line context) after a keystroke; show/update/hide the live bubble.
    /// Is the current buffer confident enough for the live bubble (same thresholds as typing)?
    /// True when `word` is on the don't-translate list (matched as lowercased English keys).
    pub fn blocked(&self, word: &str) -> bool {
        let k = word.to_lowercase();
        !k.is_empty() && self.never.contains(&k)
    }
    /// Keys typed on the Thai layout that are always offered as the English they spell: `REV_ALWAYS`, and the
    /// don't-translate list (a word kept as English one way is the English meant the other way).
    fn rev_wanted(&self, typed: &str) -> bool {
        let k = typed.to_lowercase();
        REV_ALWAYS.contains(&k.as_str()) || self.blocked(&k)
    }
    pub fn apply_settings(&mut self, cmd: SettingsCmd) -> bool {
        match cmd {
            SettingsCmd::AddNever(w) => self.insert_never(&w),
            SettingsCmd::RemoveNever(w) => self.remove_never(&w),
            SettingsCmd::Forget(w) => self.forget_learned(&w),
            SettingsCmd::ResetLearning => { self.personal.reset(); self.rank.reset(); self.events_since_save += 1; if !self.auto_undone.is_empty() { self.auto_undone.clear(); self.prefs_dirty = true } true }
            SettingsCmd::SetAutoConvert(on) => { let changed = self.opts.auto_convert != on; self.opts.auto_convert = on; changed }
            SettingsCmd::SetAutoLevel(l) => { let changed = self.opts.auto_level != l; self.opts.auto_level = l; changed }
            SettingsCmd::SetCompletion(m) => { let changed = self.opts.complete != m; self.opts.complete = m; changed }
            SettingsCmd::SetCompleteIdle(d) => { let changed = self.opts.complete_idle != d; self.opts.complete_idle = d; changed }
            SettingsCmd::SetTabHold(d) => { let changed = self.opts.tab_hold != d; self.opts.tab_hold = d; changed }
            SettingsCmd::SetLearnWords(on) => { let changed = self.opts.learn_words != on; self.opts.learn_words = on; changed }
            SettingsCmd::SetAccept(a) => { let changed = self.opts.accept != a; self.opts.accept = a; changed }
            SettingsCmd::SetTabKey(t) => { let changed = self.opts.tab_key != t; self.opts.tab_key = t; changed }
            SettingsCmd::SetPickCtrl(on) => { let changed = self.opts.pick_ctrl != on; self.opts.pick_ctrl = on; changed }
            SettingsCmd::SetPickArrows(on) => { let changed = self.opts.pick_arrows != on; self.opts.pick_arrows = on; changed }
            SettingsCmd::SetInputBadge(on) => { let changed = self.opts.input_badge != on; self.opts.input_badge = on; changed }
            SettingsCmd::SetBadgeIdle(d) => { let changed = self.opts.badge_idle != d; self.opts.badge_idle = d; changed }
            SettingsCmd::SetNextWord(on) => { let changed = self.opts.next_word != on; self.opts.next_word = on; changed }
            SettingsCmd::SetBubbleLayout(l) => { let changed = self.opts.bubble != l; self.opts.bubble = l; changed }
            SettingsCmd::ForgetWords => { self.words = Arc::default(); self.rank.reset(); if let Some(p) = &self.predict { p.forget() } self.pred_ask = None; self.pred_answer = None; self.pred_shown = None; self.events_since_save += 1; true }
            SettingsCmd::SetPredict(on) => { let changed = self.opts.predict != on; self.opts.predict = on; self.pred_ask = None; self.pred_answer = None; self.pred_shown = None; self.pred_next_ask = None; self.pred_next_answer = None; changed }
            SettingsCmd::SetRewrite(c) => { let changed = self.rewrite != c; self.rewrite = c; changed }
            SettingsCmd::SetCheckUpdates(on) => { let changed = self.check_updates != on; self.check_updates = on; changed }
            // handled by `App` (it owns the off-app list and the app in front), not the engine's own settings
            SettingsCmd::AppOff { .. } | SettingsCmd::AppOn(_) | SettingsCmd::SetMenuBarIcon(_) => false,
        }
    }
    pub fn settings_snapshot(&self) -> SettingsSnap {
        SettingsSnap { never: self.never.iter().cloned().collect(), learned: self.personal.learned(), completion: self.opts.complete, complete_idle: self.opts.complete_idle, tab_hold: self.opts.tab_hold, learn_words: self.opts.learn_words, predict: self.opts.predict, accept: self.opts.accept, tab_key: self.opts.tab_key, pick_ctrl: self.opts.pick_ctrl, pick_arrows: self.opts.pick_arrows, input_badge: self.opts.input_badge, badge_idle: self.opts.badge_idle, next_word: self.opts.next_word, bubble: self.opts.bubble, auto_convert: self.opts.auto_convert, auto_level: self.opts.auto_level, words_learned: self.words.len(), rewrite: self.rewrite.clone(), check_updates: self.check_updates, menu_bar_icon: Default::default(), off_apps: vec![] }
    }
    /// Hide a bubble whose current word was just blocked.
    pub fn hide_if_blocked(&mut self) -> Vec<Action> {
        if !self.blocked(&self.word) || self.bubble.is_empty() || self.cycle.is_some() { return vec![] }
        let mut acts = vec![];
        self.show(vec![], &mut acts);
        acts
    }
    fn insert_never(&mut self, raw: &str) -> bool {
        let Some(k) = normalize_word(raw) else { return false };
        self.never.insert(k)
    }
    fn remove_never(&mut self, raw: &str) -> bool {
        let Some(k) = normalize_word(raw) else { return false };
        self.never.remove(&k)
    }
    fn forget_learned(&mut self, raw: &str) -> bool {
        let undone = normalize_word(raw).is_some_and(|k| self.auto_undone.remove(&k));
        if undone { self.prefs_dirty = true }
        if !self.personal.forget(raw) { return undone }
        self.events_since_save += 1;
        true
    }
    fn live_confident(&self) -> bool {
        let typed = &self.word;
        if self.blocked(typed) { return false }
        if typed.chars().count() < self.opts.live_min_len { return false }
        if self.thai_active { let (p, ok) = self.rev_prob(typed); ok && p > self.opts.rev_live }
        else {
            let (p, ds) = self.prob(typed);
            ds.last().is_some_and(|d| d.valid) && p > self.band(&en_to_th(typed), self.opts.live_show)
                && (self.personal.taught(typed) || !self.english.starts(typed, &self.det, self.en_comp.as_ref()))
        }
    }
    /// Confidence a forward conversion must clear: `band` when `thai` is a dictionary word, `STRICT_BAND` otherwise.
    /// Short English prefixes and typos (`wo` -> ไน, `riht` -> พร้ะ) score in the middle band and read as nonsense Thai.
    fn band(&self, thai: &str, band: f64) -> f64 {
        if self.corrector.as_ref().is_some_and(|c| c.has(thai)) { band } else { band.max(STRICT_BAND) }
    }
    /// Show the live bubble for the buffer, replacing also the `prev` committed words before it (reverse phrase).
    fn show_live(&mut self, prev: usize, acts: &mut Vec<Action>) {
        let typed = self.word.clone();
        let text = if self.thai_active { self.rev_target(&typed) } else { en_to_th(&typed) };
        let prev = prev.min(self.line.len().saturating_sub(self.line_start.min(self.line.len())));
        let mut label = String::new();
        for c in &self.line[self.line.len() - prev..] { label += &c.typed; label += &c.after(); }
        label += &text;
        self.show(vec![BubbleItem { label, kind: BubbleKind::Live { typed, thai: text, prev } }], acts);
        self.phrase = prev + 1;
    }
    fn live_update(&mut self, acts: &mut Vec<Action>) {
        if !self.opts.live { return }
        if self.live_confident() {
            self.live_streak += 1;
            // Reverse (Thai layout -> English): confident means >= rev_live (very high), so show immediately
            // instead of waiting for `live_stable` consecutive keystrokes.
            let need = if self.thai_active { 1 } else { self.opts.live_stable };
            if self.live_streak >= need { let prev = self.live_prev(); self.show_live(prev, acts); }
        } else { self.live_streak = 0; if self.live_visible() { self.show(vec![], acts); } }
    }
    /// After an edit that left the buffer (possibly) non-empty: re-offer what is still pending, without re-stabilising.
    fn reoffer(&mut self, was_shown: bool, phrase: usize, up: &[Candidate], acts: &mut Vec<Action>) {
        if !self.word.is_empty() {
            if phrase > 1 { self.show_live(phrase - 1, acts) }                    // rest of a reverse phrase: keep it
            else if was_shown && self.live_confident() { self.live_streak = self.opts.live_stable; let prev = self.live_prev(); self.show_live(prev, acts) }
            else if was_shown { self.live_streak = 0; self.show(vec![], acts) }
            else { self.live_update(acts) }                                      // nothing shown: normal stability rules
            self.update_completions(false, up, acts);
        } else if phrase > 0 && was_shown {
            // buffer gone: the words still left on the line (reverse phrase) stay offered
            self.offer_committed(phrase, acts);
        } else { self.show(vec![], acts) }
    }
    /// Esc / Dismiss: hide the bubble, with no change to the text; nothing comes back up until the next key, and
    /// completions stay away until the word ends.
    fn dismiss(&mut self, acts: &mut Vec<Action>) { self.comp_muted = !self.word.is_empty(); self.show(vec![], acts); self.hushed = true }
    /// The Mac run loop can wake at the pause itself, between periodic ticks.
    #[cfg(target_os = "macos")]
    pub(crate) fn pause_deadline(&self) -> Option<Instant> {
        if self.opts.complete != CompleteMode::Pause || self.tab_down() || self.cycle.is_some()
            || self.comp_muted || self.hushed || self.paused || self.off { return None }
        Some(self.last_key? + self.opts.complete_idle)
    }

    /// Pause mode: the first timer tick at least `complete_idle` after a key in a word offers its completions.
    /// A Tab held `Options::tab_hold` on its own opens the ⌃⌥R rows; held past a tap (`TAB_CHORD_MIN`), its indicator shows.
    pub fn on_idle(&mut self, now: Instant) -> Vec<Action> { let mut a = self.on_idle_inner(now); self.space_hint(&mut a); a }
    fn on_idle_inner(&mut self, now: Instant) -> Vec<Action> {
        let mut acts = vec![];
        if self.paused || self.off { return acts }
        // a Tab cycle keeps the rows it started with: nothing may replace them under it (nor open the ⌃⌥R rows)
        if self.cycle.is_some() { return acts }
        if let Some(t) = self.tab_at.filter(|_| self.tab_down()) {
            let held = now.saturating_duration_since(t);
            if held >= self.opts.tab_hold {
                // starting it lets Tab go: keep it Spent so the repeats and the release type nothing
                let mut a: Vec<Action> = self.hold_off().into_iter().collect();
                // Spent first, as for Tab+R: a hotkey while Tab is Held would count as its release and type the Tab
                self.tab = TabChord::Spent; let o = self.on_key_inner(Key::Hotkey(Hotkey::Rewrite)); self.tab = TabChord::Spent; a.extend(o.actions); return a
            }
            if held >= TAB_CHORD_MIN && !self.hold_up { self.hold_up = true; acts.push(Action::Hold(Some(Hold { from: t + TAB_CHORD_MIN, full: t + self.opts.tab_hold }))) }
            // Tab belongs to the rows seen on key-down. A pause, spell
            // check or prediction must not replace them before release or a rolled key.
            return acts
        }
        // the model's answer lands a tick or two after the state that asked for it: the rows that state shows take it
        // in, without the pause's spell checker call
        let answered = self.poll_prediction() | std::mem::take(&mut self.pred_unshown);
        if answered && !self.word.is_empty() && self.opts.complete != CompleteMode::Off
            && (self.opts.complete == CompleteMode::Typing || self.last_key.is_none())
        {
            let up = self.completions_up();
            if self.opts.complete == CompleteMode::Typing || !up.is_empty() { self.update_completions(false, &up, &mut acts) }
            else { self.update_completions(true, &[], &mut acts) }
        }
        // typing stopped while focus sits in a text field: the input-language preview comes back
        if self.focus && self.opts.badge_idle.is_some_and(|idle| self.typed_at.is_some_and(|t| now.saturating_duration_since(t) >= idle)) { acts.extend(self.badge_show()); }
        // the model answers from its own thread, so the word it adds to the next-word rows can arrive after the pause
        // tick that offered the pairs: take it on a later tick, once (the row it shows keeps this quiet afterwards)
        if self.last_key.is_none() && self.word.is_empty() && self.next_word_room()
            && self.pred_next_answer.as_ref().is_some_and(|(key, _, _)| Some(*key) == self.pred_next_ask) {
            self.offer_next_words(&mut acts);
        }
        if self.last_key.is_none_or(|t| now.saturating_duration_since(t) < self.opts.complete_idle) { return acts }
        self.last_key = None;
        // English on the Thai layout: its reverse row, which the words just typed may also get. A word whose keys are
        // always offered back as the English (`ok` -> นา, `REV_ALWAYS`, or a don't-translate word) gets it after the
        // pause too, not only at the word boundary.
        if self.opts.live && self.thai_active && !self.live_visible() && (self.rev_wanted(&self.word) || self.rev_suggestable(&self.word)) { let prev = self.live_prev(); self.show_live(prev, &mut acts); }
        if self.opts.complete == CompleteMode::Pause { self.update_completions(true, &[], &mut acts); }
        self.offer_next_words(&mut acts);
        acts
    }
    /// The next-word rows: the user's own pairs and the built-in pairs after the word just finished, and the personal
    /// model's word where it has one for this line. The pairs only show once the pause has elapsed (`on_idle` calls
    /// this below that guard); an answer that lands later brings the rows up on its own tick. They join a layout flip
    /// offered for that word (`next_word_room`), after it.
    fn offer_next_words(&mut self, acts: &mut Vec<Action>) {
        if self.opts.complete == CompleteMode::Off || !self.opts.next_word { return }
        self.ask_next_word();
        self.poll_prediction();
        if self.word.is_empty() {
            if self.next_word_room() {
                let next = self.next_word_rows();
                // nothing to offer here (the caret is not after a word): the answer is spent, and the next line asks
                // again. Without this the late-answer tick would rebuild the rows every tick until a key came.
                if next.is_empty() { self.pred_next_answer = None }
                let rows: Vec<Candidate> = self.shown.iter().cloned().chain(next).collect();
                if Self::items_of(&rows) != self.bubble { self.show_candidates(rows, acts) }
            }
        }
        // Thai is typed without spaces: a run that ends on a dictionary word offers the next one, ahead of the
        // completions of that word
        else if self.thai_active && self.bubble.iter().all(|b| matches!(b.kind, BubbleKind::Complete { .. })) {
            let rows = self.thai_next_rows();
            if !rows.is_empty() {
                let mut items = rows;
                for c in self.completions_up() { if items.len() < 3 && !items.iter().any(|r| r.item == c.item) { items.push(c) } }
                if Self::items_of(&items) != self.bubble { self.show_candidates(items, acts) }
            }
        }
    }
    /// The items of `rows`, in order: what "did the bubble change?" is asked of.
    fn items_of(rows: &[Candidate]) -> Vec<BubbleItem> { rows.iter().map(|c| c.item.clone()).collect() }
    /// The words to offer after `prev`: the pairs (`next_words`), and the personal model's word in the last slot when
    /// it has one for this line and clears the prediction floor (the pairs know the language and this user's habits,
    /// the model reads the line). Admission is decided before the truncation, so a dropped model word does not cost a
    /// pair its slot.
    fn next_words_here(&self, prev: &str, lang: InputLang) -> Vec<(String, Src, Option<f64>)> {
        let mut words = self.next_words(prev, lang);
        if let Some((w, conf)) = self.predicted_next() {
            if !words.iter().any(|(x, ..)| *x == w) && self.opts.floors.admits(Src::Prediction, Some(conf)) {
                words.truncate(NEXT_WORDS - 1);
                words.push((w, Src::Prediction, Some(conf)));
            }
        }
        words
    }
    /// The words likely to follow `prev` in `lang`: first the ones this user finished after it at least twice
    /// (`NEXT_WORD_MINE`, from `words` while `learn_words` is on), best first; then the corpus pairs after it, each at
    /// least `NEXT_WORD_SHARE` of them (`thank` → you; nothing after `you`, where no word stands out). Each carries its
    /// source: the user's pairs have no probability, the corpus pairs carry their share.
    fn next_words(&self, prev: &str, lang: InputLang) -> Vec<(String, Src, Option<f64>)> {
        let cx = self.context(Some(prev), lang);
        if cx.prev.is_none() { return vec![] }
        let mut words: Vec<(String, Src, Option<f64>)> = vec![];
        if let Some(memory) = cx.memory {
            let mut mine: Vec<(&str, f64)> = memory.followers(prev).filter(|&(w, n)| n >= NEXT_WORD_MINE && lang_of(w) == lang && !self.blocked(w)).collect();
            mine.sort_by(|a, b| b.1.total_cmp(&a.1));
            words.extend(mine.into_iter().take(NEXT_WORDS).map(|(w, _)| (w.to_string(), Src::NextWord, None)));
        }
        let comp = match lang { InputLang::Thai => &self.thai_comp, InputLang::Latin => &self.en_comp };
        let (Some(comp), Some(b)) = (comp, cx.bigrams) else { return words };
        // ponytail: one word of context; a longer one needs trigrams or a language model (docs/research)
        let mass = b.mass(prev);
        for (w, c) in b.followers(prev).take(NEXT_WORDS).take_while(|(_, c)| *c >= NEXT_WORD_SHARE * mass) {
            if words.len() == NEXT_WORDS { break }
            if comp.knows(w) && !self.blocked(w) && !words.iter().any(|(x, ..)| x == w) { words.push((w.to_string(), Src::NextWord, (mass > 0.0).then(|| c / mass))) }
        }
        words
    }
    /// The next-word rows may come up: the bubble is down, or holds only the layout flip of the word just typed
    /// (`ok ` → นา), which they join after (Tab still applies the flip).
    fn next_word_room(&self) -> bool { self.bubble.iter().all(|b| matches!(b.kind, BubbleKind::Convert { .. })) }
    /// The next words when the caret sits after a word and a space, in the input language. Applied like a completion
    /// of nothing. None at the start of a line.
    fn next_word_rows(&self) -> Vec<Candidate> {
        if self.comp_muted || !self.line.last().is_some_and(|c| c.after().ends_with(' ')) { return vec![] }
        let Some(prev) = self.word_before(self.line.len()).map(|w| w.to_lowercase()) else { return vec![] };
        let lang = if self.thai_active { InputLang::Thai } else { InputLang::Latin };
        self.next_words_here(&prev, lang).into_iter()
            .map(|(w, src, conf)| Candidate { item: BubbleItem { label: w.clone(), kind: BubbleKind::Complete { typed: String::new(), insert: w } }, conf, src })
            .collect()
    }
    /// The next words after the Thai run being typed, when its last word is a dictionary word (`แซ่บ` → มาก). Applied
    /// like a completion of the run, labelled with the next word only.
    fn thai_next_rows(&self) -> Vec<Candidate> {
        if self.comp_muted || self.blocked(&self.word) { return vec![] }
        let run = en_to_th(&self.word);
        let d = &self.det.th_dict;
        let Some(last) = d.segment(&run).last().map(|w| w.to_string()).filter(|w| d.has(w)) else { return vec![] };
        self.next_words_here(&last, InputLang::Thai).into_iter()
            .map(|(w, src, conf)| Candidate { item: BubbleItem { label: w.clone(), kind: BubbleKind::Complete { typed: self.word.clone(), insert: format!("{run}{w}") } }, conf, src })
            .collect()
    }
    /// The completion rows on the bubble now, with their scores.
    fn completions_up(&self) -> Vec<Candidate> { self.shown.iter().filter(|c| matches!(c.item.kind, BubbleKind::Complete { .. })).cloned().collect() }
    /// Re-derive the completion rows under the live row (if it is up); stale ones go. `idle`: the pause has elapsed.
    /// `up`: the rows that were on the bubble before this key.
    fn update_completions(&mut self, idle: bool, up: &[Candidate], acts: &mut Vec<Action>) {
        self.poll_prediction();
        let ask = match (self.opts.complete, idle) {
            (CompleteMode::Typing, false) => Some(Ask::Typing),
            (CompleteMode::Pause, false) if !up.is_empty() => Some(Ask::Refresh),
            (CompleteMode::Pause, true) => Some(Ask::Pause),
            _ => None,
        };
        let (rows, lead) = ask.map_or_else(|| (vec![], None), |ask| self.completion_rows(ask, if ask == Ask::Refresh { up } else { &[] }));
        if ask == Some(Ask::Pause) { self.spell_lead = lead }
        if rows.is_empty() && !self.bubble.iter().any(|b| matches!(b.kind, BubbleKind::Complete { .. })) { return }
        let live = self.shown.first().filter(|c| matches!(&c.item.kind, BubbleKind::Live { typed, .. } if *typed == self.word)).cloned();
        let items: Vec<Candidate> = live.into_iter().chain(rows).collect();
        if Self::items_of(&items) != self.bubble { self.show_candidates(items, acts) }
    }
    /// What the line shows in front of `line[..upto]`: every committed word with the boundary after it.
    fn shown_line(&self, upto: usize) -> String {
        self.line[self.line_start.min(upto)..upto].iter().map(|c| format!("{}{}", c.shown(), c.after())).collect()
    }
    /// What the predictor reads as the line so far: the words of the shown text with the gaps between them
    /// (`typethai_core::predict`), tail-capped the way the model's own clients cap a query.
    fn predict_text(&self, upto: usize) -> String {
        let shown = self.shown_line(upto);
        let n = shown.chars().count();
        let tail: String = if n > PREDICT_BEFORE_CHARS { shown.chars().skip(n - PREDICT_BEFORE_CHARS).collect() } else { shown };
        typethai_core::predict::engine_text(&tail, &self.det.th_dict)
    }
    /// Give the finished line to the predictor. A line is given once, when it ends (Enter, or the line is forgotten),
    /// which is the moment a chat prompt would be submitted: what the user typed within the line reaches the model
    /// through the words around the word being completed.
    fn learn_line(&mut self) {
        if self.line_learned || !self.opts.learn_words || self.predict.is_none() { return }
        self.line_learned = true;
        let text = self.predict_text(self.line.len());
        // an Enter with no words we track (an empty field, a terminal prompt we cannot read) has nothing to learn from
        if text.is_empty() { return }
        if let Some(p) = &self.predict { p.learn(text) }
    }
    /// Take the predictor's answers. The thread answers at most one query at a time and may answer none, so only a
    /// reply for the query the user is still on counts; the others are the states already typed past.
    fn poll_prediction(&mut self) -> bool {
        let Some(p) = &self.predict else { return false };
        let mut answered = false;
        while let Some((key, suffix, confidence)) = p.answer() {
            if key & NEXT_WORD_KEY != 0 { self.pred_next_answer = Some((key, confidence, suffix)); answered = true; continue }
            let Some((asked, tail, thai)) = self.pred_ask.clone() else { continue };
            if asked != key { continue }
            let typed = format!("{tail}{suffix}");
            // Latin words come back lowercased; the row is what the keys typed, case included
            let word = if thai { typed } else { typethai_core::completer::recase(&typed, &tail) };
            self.pred_answer = Some((key, confidence, word));
            self.pred_unshown = true;
            answered = true;
        }
        answered
    }
    /// Ask the predictor for the word that follows the line, once per line state: the answer is in hand by the pause
    /// that shows the next-word rows. The context is the line as the model reads it (`predict_text`).
    fn ask_next_word(&mut self) {
        if !self.opts.predict || self.predict.is_none() { self.pred_next_ask = None; self.pred_next_answer = None; return }
        let text = self.predict_text(self.line.len());
        let key = query_key(&text, "", "", self.thai_active) | NEXT_WORD_KEY;
        if self.pred_next_ask == Some(key) { return }
        self.pred_next_ask = Some(key);
        self.pred_next_answer = None;
        if let Some(p) = &self.predict { p.next_word(key, text) }
    }
    /// The word the predictor offers after the line's last word, when its answer for this line state is in: a name,
    /// jargon or a habit of this user's that the built-in word pairs do not have.
    fn predicted_next(&self) -> Option<(String, f64)> {
        let (key, confidence, word) = self.pred_next_answer.as_ref()?;
        (Some(*key) == self.pred_next_ask && !word.is_empty()).then(|| (word.clone(), *confidence))
    }
    /// The row the predictor offers for the word being typed: `(label, insert, confidence)`, or None while its answer
    /// is on the way. The query is asked once per state of the word; until the answer arrives the word last shown
    /// stays, as long as the user is still typing into it.
    fn predicted(&mut self, head: &str, tail: &str, thai: bool, ask: Ask) -> Option<(String, String, f64)> {
        if !self.opts.predict || tail.is_empty() || self.predict.is_none() { return None }
        let line = self.shown_line(self.line.len());
        let key = query_key(&line, head, tail, thai);
        if let Some((answer, confidence, word)) = self.pred_answer.clone() {
            if answer == key {
                self.pred_unshown = false;
                if ask.gated() && confidence < self.opts.complete_conf { return None }
                self.pred_shown = Some((line, thai, word.clone(), confidence));
                return Some((word.clone(), format!("{head}{word}"), confidence))
            }
        }
        if let Some((shown, shown_thai, word, confidence)) = self.pred_shown.clone() {
            if shown == line && shown_thai == thai && word.len() > tail.len() && word.starts_with(tail) {
                return Some((word.clone(), format!("{head}{word}"), confidence))
            }
        }
        if self.pred_ask.as_ref().is_none_or(|(asked, ..)| *asked != key) {
            let before = typethai_core::predict::engine_text(&format!("{line}{head}"), &self.det.th_dict);
            self.pred_ask = Some((key, tail.to_string(), thai));
            self.pred_answer = None; self.pred_unshown = false;
            if let Some(p) = &self.predict { p.ask(key, before, tail.to_string()) }
        }
        None
    }
    /// Completions of the buffer, at most 3 rows with the live row. Thai (a Thai layout run, or a wrong-layout word the
    /// live row converts): the run's last word is completed and the rest kept, labelled with that word only. Otherwise
    /// an English word. `ask` sets the length, the gate and the spell checker; rows in `carry` that still extend the
    /// buffer fill what is left, except the spell checker's lead row (`spell_lead`), which stays first. Also returns the
    /// row the spell checker put first, if it did.
    fn completion_rows(&mut self, ask: Ask, carry: &[Candidate]) -> (Vec<Candidate>, Option<String>) {
        if self.comp_muted || self.word.is_empty() || self.blocked(&self.word) { return (vec![], None) }
        let live = self.bubble.first().and_then(|b| match &b.kind { BubbleKind::Live { typed, thai, .. } if *typed == self.word => Some(thai.clone()), _ => None });
        // English typed on the Thai layout: the reverse live row is what was meant. A word the app always offers back
        // (`ok` -> นา) keeps its Thai completions under that row instead, so the bubble holds both readings.
        if self.thai_active && live.is_some() && !self.rev_wanted(&self.word) { return (vec![], None) }
        let (min, k) = (ask.min_len(), 3 - usize::from(live.is_some()));
        let conf = self.opts.complete_conf;
        let gate = |c: &Completions| !ask.gated() || c.confidence >= conf;
        let thai = self.thai_active || live.is_some();
        // `reading`: the buffer as the rows read it, `head` its part kept in front of each completed word, `tail` the
        // word being typed (Thai runs are not separated by spaces, so the row keeps the head in front of it)
        let mut lead = None;
        let (head, reading, tail, found) = if thai {
            let Some(comp) = &self.thai_comp else { return (vec![], None) };
            let run = en_to_th(&self.word);
            let Some(at) = thai_tail(&run, &self.det.th_dict, comp, 1, self.opts.slips.as_ref(), Some(&self.det.thai)).filter(|&at| run.chars().count() - at >= min) else { return (vec![], None) };
            let (head, tail) = run.split_at(run.char_indices().nth(at).map_or(run.len(), |(b, _)| b));
            // the word before the tail in the run, else the one the line shows before the run
            let d = &self.det.th_dict;
            let prev = match d.segment(head).last() { Some(w) => d.has(w).then(|| w.to_string()), None => self.word_before(self.line.len()) };
            (head.to_string(), run.clone(), tail.to_string(), comp.complete(tail, k, self.context(prev.as_deref(), InputLang::Thai)))
        } else {
            let w = self.word.as_str();
            // an English word is asked from its first letter: `t` offers the frequency list's `the`, the way a ghost
            // text does. Noise stays away by itself — `complete_conf` gates Typing-mode rows (0.4), and the pause is
            // what a Pause-mode row waited for.
            if !w.chars().all(|c| c.is_ascii_alphabetic() || c == '\'') { return (vec![], None) }
            let Some(comp) = &self.en_comp else { return (vec![], None) };
            let prev = self.word_before(self.line.len());
            let mut found = comp.complete(w, k, self.context(prev.as_deref(), InputLang::Latin));
            if ask.spells() { if let Some(sp) = &self.speller {
                // keep the typed prefix's case: the checker may capitalise
                let mut theirs = sp.completions(&self.text_before(self.line.len()), w).into_iter()
                    .filter_map(|g| g.get(w.len()..).filter(|r| !r.is_empty() && g[..w.len()].eq_ignore_ascii_case(w)).map(|rest| format!("{w}{rest}")));
                // the checker ranks by the line and the words the user taught the system: its best leads, the model's
                // words follow, and its others fill what is left
                if let Some(first) = theirs.next() {
                    found.words.retain(|f| !f.eq_ignore_ascii_case(&first));
                    found.words.insert(0, first.clone()); found.words.truncate(k); lead = Some(first);
                }
                for g in theirs {
                    if found.words.len() >= k { break }
                    if !found.words.iter().any(|f| f.eq_ignore_ascii_case(&g)) { found.words.push(g) }
                }
            } }
            (String::new(), w.to_string(), w.to_string(), found)
        };
        // the contextual predictor's word leads the rows that follow the spell checker's, and stands on its own: a word
        // the frequency list does not have, typed before, is exactly what the model is for
        let predicted = self.predicted(&head, &tail, thai, ask);
        if !gate(&found) && predicted.is_none() { return (vec![], None) }
        // one offer, one completion score: every completion candidate carries `found.confidence`, so the gate admits or
        // drops the source as a whole rather than deleting the tail of a stable shortlist. Only when the offer has no
        // score at all (no words from the list) do the carried rows keep theirs.
        let offer_conf = found.confidence;
        let typed = self.word.clone();
        let carried: Vec<Candidate> = carry.iter().filter(|c| match &c.item.kind {
            BubbleKind::Complete { insert, .. } => insert.len() > reading.len() && insert.starts_with(&reading),
            _ => false,
        }).cloned().collect();
        let kept_lead = carried.iter().find(|c| matches!(&c.item.kind, BubbleKind::Complete { insert, .. } if self.spell_lead.as_ref() == Some(insert))).cloned();
        // a carried row is re-issued for the word as it reads now, keeping its text; its source and score are the new
        // offer's when there is one
        let normalize = |c: Candidate| {
            let label = c.item.label;
            let kind = match c.item.kind { BubbleKind::Complete { insert, .. } => BubbleKind::Complete { typed: typed.clone(), insert }, kind => kind };
            let item = BubbleItem { label, kind };
            if offer_conf > 0.0 { Candidate::scored(item, Src::Completion, offer_conf) } else { Candidate { conf: c.conf, src: c.src, item } }
        };
        let kept_lead = kept_lead.map(|c| {
            let label = c.item.label;
            let kind = match c.item.kind { BubbleKind::Complete { insert, .. } => BubbleKind::Complete { typed: typed.clone(), insert }, kind => kind };
            Candidate::bare(BubbleItem { label, kind }, Src::Completion)
        });
        let extensions = found.words.into_iter().map(|w| {
            let insert = format!("{head}{w}");
            Candidate::scored(BubbleItem { label: w, kind: BubbleKind::Complete { typed: self.word.clone(), insert } }, Src::Completion, offer_conf)
        });
        let predicted = predicted.map(|(label, insert, conf)| {
            Candidate::scored(BubbleItem { label, kind: BubbleKind::Complete { typed: self.word.clone(), insert } }, Src::Prediction, conf)
        });
        let mut rows: Vec<Candidate> = vec![];
        for c in kept_lead.into_iter().chain(predicted).chain(extensions).chain(carried.into_iter().map(|c| normalize(c))) {
            if rows.len() == k { break }
            let Some(insert) = (match &c.item.kind { BubbleKind::Complete { insert, .. } => Some(insert.clone()), _ => None }) else { continue };
            if live.as_deref() == Some(insert.as_str()) || rows.iter().any(|r| matches!(&r.item.kind, BubbleKind::Complete { insert: i, .. } if *i == insert)) { continue }
            rows.push(c);
        }
        (rows, lead)
    }
    /// Offer the last `n` committed words again (word buffer empty, caret right after them).
    fn offer_committed(&mut self, n: usize, acts: &mut Vec<Action>) {
        let avail = self.line.len().saturating_sub(self.line_start.min(self.line.len()));
        let Some(c) = self.line.last().cloned() else { return self.show(vec![], acts) };
        if n == 0 || avail == 0 || c.converted.is_some() || c.rev != self.thai_active { return self.show(vec![], acts) }
        if c.rev {
            let k = (n - 1).min(avail - 1);
            let start = self.line.len() - 1 - k;
            if self.line[start..].iter().any(|w| !w.rev || w.converted.is_some()) { return self.show(vec![], acts) }
            let mut label = String::new(); for w in &self.line[start..] { label += &w.typed; label += &w.after(); }
            let label = label.trim_end().to_string();
            self.show(vec![BubbleItem { label, kind: BubbleKind::ConvertPrev { k } }], acts); self.phrase = k + 1;
        } else {
            let t = en_to_th(&c.typed);
            self.show(vec![BubbleItem { label: t.clone(), kind: BubbleKind::Convert { typed: c.typed.clone(), thai: t } }], acts); self.phrase = 1;
        }
    }
    /// The caret is right after a word inserted mid-word (an accepted completion or live row) that is in the active
    /// layout: a letter or Backspace edits it as the buffer again, as if it had been typed. Its Undo is given up.
    fn resume_glued(&mut self) {
        if !self.word.is_empty() { return }
        let Some(text) = self.line.last().filter(|c| c.boundary.is_none() && c.extra.is_empty()).and_then(|c| c.converted.as_deref()) else { return };
        let keys = if self.thai_active { th_text_to_keys(text) } else { text.is_ascii().then(|| text.to_string()) };
        let Some(keys) = keys else { return };
        self.line.pop();
        if self.line_start > self.line.len() { self.line_start = self.line.len(); }
        self.word = keys;
    }
    /// The words `text` shows: an English word without the punctuation around it, or a Thai run split into dictionary
    /// words. None is anything else (digits, symbols, Thai the dictionary does not cover); it ends a chain of words.
    fn screen_words(&self, text: &str) -> Vec<Option<String>> {
        if lang_of(text) == InputLang::Thai {
            let d = &self.det.th_dict;
            return d.segment(text).into_iter().map(|w| (d.has(w) && !w.chars().any(char::is_numeric)).then(|| w.to_string())).collect()
        }
        let core = text.trim_matches(|c: char| !c.is_alphanumeric());
        vec![(!core.is_empty() && core.chars().all(|c| c.is_ascii_alphabetic())).then(|| core.to_ascii_lowercase())]
    }
    /// What the line shows in front of `line[j]` (the buffer, with `j` = `line.len()`), as the spell checker's context.
    fn text_before(&self, j: usize) -> String { spell_context(&self.shown_line(j)).to_string() }
    /// The last word `line[j - 1]` shows, unless a line break follows it.
    fn word_before(&self, j: usize) -> Option<String> {
        let c = self.line.get(j.checked_sub(1)?)?;
        if c.after().contains('\n') { return None }
        self.screen_words(c.shown()).pop().flatten()
    }
    /// What the bubble about to show is about (`rank::Ctx`): the buffer being typed, or the word just finished — a
    /// boundary offers it before it reaches `line`, and the rows name the text they would replace. Rows for one word,
    /// however many keystrokes refreshed them, are one offer in the rank log.
    fn offer_ctx(&self, items: &[BubbleItem]) -> Ctx {
        let w = if !self.word.is_empty() { self.word.clone() } else {
            items.iter().find_map(|i| match &i.kind {
                BubbleKind::Live { typed, .. } | BubbleKind::Convert { typed, .. } => Some(typed.clone()),
                BubbleKind::Typo { word } => Some(word.clone()),
                BubbleKind::RealWord { typed, .. } => Some(typed.clone()),
                BubbleKind::UndoConversion => Some(i.label.clone()),
                _ => None,
            }).or_else(|| self.line.last().map(|c| c.shown().to_string())).unwrap_or_default()
        };
        Ctx { line: self.line.len(), w, prev: self.word_before(self.line.len()), rev: self.thai_active }
    }
    /// Give the committed words not learned yet to the word memory, as they are on screen now: what a conversion
    /// replaced is learned as its result. Runs when the next word starts (no bubble can change them any more) and
    /// before the line is forgotten.
    fn settle(&mut self) {
        let from = self.line.iter().rposition(|c| c.learned).map_or(0, |i| i + 1);
        for j in from..self.line.len() {
            self.line[j].learned = true;
            if !self.opts.learn_words || self.blocked(&self.line[j].typed) { continue }
            let mut prev = self.word_before(j);
            for w in self.screen_words(self.line[j].shown()) {
                if let Some(w) = &w {
                    Arc::make_mut(&mut self.words).learn(prev.as_deref().filter(|p| lang_of(p) == lang_of(w)), w);
                    self.events_since_save += 1;
                }
                prev = w;
            }
        }
    }
    /// Backspace: edit the buffer; at a word's end (only its boundary/extra spaces left) step back into that word.
    fn on_backspace(&mut self) -> Outcome {
        let mut a = vec![]; let shown = self.bubble_visible(); let phrase = self.phrase; let up = self.completions_up();
        self.resume_glued();
        if self.word.pop().is_some() {
            // word fully deleted: one fewer word left in the phrase
            let phrase = if self.word.is_empty() { phrase.saturating_sub(1) } else { phrase };
            self.reoffer(shown, phrase, &up, &mut a);
            return Outcome { swallow: false, actions: a }
        }
        match self.line.last_mut() {
            Some(c) if !c.extra.is_empty() => {
                // an extra space / newline after the word: still right after it, bubble unchanged
                c.extra.pop();
                if c.extra.is_empty() && c.boundary != Some(Boundary::Enter) { /* only the word's own boundary left */ }
            }
            Some(c) if c.as_typed() && c.rev == self.thai_active => {
                // the boundary itself is deleted: the caret is back inside that word -> it becomes the buffer again
                let c = self.line.pop().unwrap();
                if c.boundary == Some(Boundary::Enter) { self.line_start = 0; }
                if self.line_start > self.line.len() { self.line_start = self.line.len(); }
                self.word = c.typed;
                self.reoffer(shown, phrase, &up, &mut a);
            }
            _ => { a = self.reset(); self.phrase = 0; }   // text we can't track (converted / other layout / unknown)
        }
        Outcome { swallow: false, actions: a }
    }
    /// Option/Ctrl+Backspace: the previous word (and the spaces after it) is deleted.
    fn on_word_delete(&mut self) -> Outcome {
        let mut a = vec![]; let shown = self.bubble_visible(); let phrase = self.phrase;
        if !self.word.is_empty() { self.word.clear(); }
        else if let Some(c) = self.line.last() {
            if c.after().contains('\n') { a = self.reset(); return Outcome { swallow: false, actions: a } } // crosses a line: untracked
            self.line.pop();
        } else { a = self.reset(); return Outcome { swallow: false, actions: a } }
        self.live_streak = 0;
        let left = phrase.saturating_sub(1);
        if shown && left > 0 { self.offer_committed(left, &mut a) } else { self.show(vec![], &mut a) }
        Outcome { swallow: false, actions: a }
    }
    /// Enter ends the line and closes the bubble, as Esc would: what was offered is dismissed, not carried to the next
    /// line. The word is still committed (undo and ⌃⌥R can reach it).
    fn on_enter(&mut self) -> Outcome {
        let was = self.bubble_visible();
        let mut o = self.on_boundary(Boundary::Enter);
        o.actions.retain(|a| !matches!(a, Action::ShowBubble(_) | Action::Select(_)));
        if !self.bubble.is_empty() { self.bubble.clear(); self.shown.clear(); self.live = false; self.phrase = 0; }
        if was && !o.actions.contains(&Action::HideBubble) { o.actions.push(Action::HideBubble) }
        o
    }
    fn on_boundary(&mut self, b: Boundary) -> Outcome {
        self.tab_pending = false;
        // a pause after a space may offer the next word
        self.live_streak = 0; self.comp_muted = false; self.last_key = (b == Boundary::Space).then(Instant::now);
        let typed = std::mem::take(&mut self.word);
        let mut acts = vec![]; let mut swallow = false;
        if typed.is_empty() {
            // extra spaces / Enters after a word: pass through; the bubble for the last word stays applicable
            if let Some(c) = self.line.last_mut() { c.extra.push_str(b.text()); }
            if b == Boundary::Enter { self.new_line(); }
            return Outcome::pass()
        }
        if self.thai_active { return self.on_boundary_rev(typed, b) }
        let prev = self.word_before(self.line.len());
        let (p, ds) = self.prob(&typed);
        let d = ds.last().unwrap();
        let thai = d.candidate.clone();
        let mut converted = None;
        if self.blocked(&typed) {
            self.show(vec![], &mut acts);
            self.line.push(Committed { orig: typed.clone(), typed, converted: None, boundary: Some(b), rev: false, with_prev: 0, extra: String::new(), learned: false, auto: false });
            if b == Boundary::Enter { self.new_line(); }
            return Outcome { swallow: false, actions: acts };
        }
        if self.auto_now(&typed) {
            // "Auto-convert when sure": replace at the boundary, the bubble offers the undo
            swallow = true; converted = Some(thai.clone());
            acts.push(self.replace(&typed, &thai, Some(b)));
            let mut items = vec![BubbleItem { label: typed.clone(), kind: BubbleKind::UndoConversion }];
            items.extend(self.typo_items(&thai, prev.as_deref()));
            self.show(items, &mut acts);
        } else if d.valid && p > self.band(&thai, self.opts.suggest_band) {
            // default: the boundary passes through untouched; the bubble offers the conversion (Tab / hotkey applies)
            let mut items = vec![BubbleItem { label: thai.clone(), kind: BubbleKind::Convert { typed: typed.clone(), thai: thai.clone() } }];
            // the best English spelling stays in reach right under the Thai reading
            let en = self.en_items(&self.text_before(self.line.len()), &typed, prev.as_deref());
            items.extend(en.first().cloned());
            for t in self.typo_items(&thai, prev.as_deref()) { if t.label != thai { items.push(t) } }
            items.extend(en.into_iter().skip(1));
            items.truncate(3);
            self.show(items, &mut acts); self.phrase = 1;
        } else {
            // left as English: offer spelling corrections, else a real-word fix of the word before it (or of this one,
            // when punctuation ends its run)
            let mut en = self.en_items(&self.text_before(self.line.len()), &typed, prev.as_deref());
            if en.is_empty() && b == Boundary::Space { en.extend(self.real_word_row(&typed)) }
            self.show(en, &mut acts); self.phrase = 0;
        }
        let auto = converted.is_some();
        self.line.push(Committed { orig: typed.clone(), typed, converted, boundary: Some(b), rev: false, with_prev: 0, extra: String::new(), learned: false, auto });
        if b == Boundary::Enter { self.new_line(); }
        Outcome { swallow, actions: acts }
    }
    /// Reverse direction at a word boundary: flip the Thai reading back to the typed English only at very high confidence.
    fn on_boundary_rev(&mut self, typed: String, b: Boundary) -> Outcome {
        let mut acts = vec![]; let mut swallow = false; let mut converted = None;
        let thai = en_to_th(&typed);
        let target = self.rev_target(&typed);
        if self.rev_wanted(&typed) {
            self.show(vec![BubbleItem { label: target.clone(), kind: BubbleKind::ConvertPrev { k: 0 } }], &mut acts); self.phrase = 1;
            self.line.push(Committed { typed, orig: thai, converted: None, boundary: Some(b), rev: true, with_prev: 0, extra: String::new(), learned: false, auto: false });
            if b == Boundary::Enter { self.new_line(); }
            return Outcome { swallow: false, actions: acts };
        }
        let (p, ok) = self.rev_prob(&typed);
        let sure = ok && p > self.opts.rev_auto;
        if self.auto_now(&typed) {
            // "Auto-convert when sure": this word alone, as the keys were typed (no spelling guess, no earlier words)
            swallow = true; converted = Some(typed.clone());
            acts.push(self.replace(&thai, &typed, Some(b)));
            self.show(vec![BubbleItem { label: thai.clone(), kind: BubbleKind::UndoConversion }], &mut acts);
        } else if sure || self.rev_suggestable(&typed) {
            // right context: up to 3 preceding words left as Thai (e.g. "i" = ร) are re-scored now that
            // this word follows them, and offered together with it if they clear `rev_prev`
            let k = self.rev_prev_count(&typed);
            let start = self.line.len() - k;
            let mut label = String::new(); for c in &self.line[start..] { label += &self.rev_target(&c.typed); label += &c.after(); }
            label += &target;
            self.show(vec![BubbleItem { label, kind: BubbleKind::ConvertPrev { k } }], &mut acts); self.phrase = k + 1;
        } else if b == Boundary::Space && REV_AT_SPACE.contains(&typed.as_str()) {
            self.show(vec![BubbleItem { label: typed.clone(), kind: BubbleKind::ConvertPrev { k: 0 } }], &mut acts); self.phrase = 1;
        } else { self.show(vec![], &mut acts); }
        let auto = converted.is_some();
        self.line.push(Committed { typed, orig: thai, converted, boundary: Some(b), rev: true, with_prev: 0, extra: String::new(), learned: false, auto });
        if b == Boundary::Enter { self.new_line(); }
        Outcome { swallow, actions: acts }
    }
    /// The rule a finished word must clear to be converted with no key pressed, or None when automatic conversion is
    /// off, the platform has not vouched for the field (`auto_safe`), or the word is one it must never touch: on the
    /// don't-translate list, rated down, undone after an earlier automatic conversion, too short, or an address.
    fn auto_rule(&self, typed: &str) -> Option<AutoRule> {
        if !self.opts.auto_convert || !self.auto_safe || self.auto_app_excluded || self.off || self.paused { return None }
        let r = self.opts.auto_level.rule();
        if typed.chars().count() < r.min_keys || self.blocked(typed) || self.rated_down(typed) || looks_like_address(typed) { return None }
        if normalize_word(typed).is_some_and(|k| self.auto_undone.contains(&k)) { return None }
        Some(r)
    }
    /// What the automatic-conversion rule reads for `typed`, a word about to end, in the active direction (`AutoScore`).
    /// Forward: the personal flip probability, whether the Thai reading is valid, whether it is a dictionary word.
    /// Reverse: the reverse model's probability, whether the keys are convertible, whether they spell an English word
    /// the completer knows whose Thai reading is not a Thai word.
    pub(crate) fn auto_score(&self, typed: &str) -> AutoScore {
        if self.thai_active {
            let Some((p, d)) = self.rev_score(typed) else { return AutoScore::default() };
            let core = typed.trim_end_matches(|c: char| matches!(c, '.' | ',' | '!' | '?' | ';' | ':'));
            let known = !d.th_word && !core.is_empty() && core.chars().all(|c| c.is_ascii_alphabetic() || c == '\'') && (self.en_comp.as_ref().is_some_and(|c| c.has(core)) || self.det.en_words.contains(&core.to_ascii_lowercase()));
            AutoScore { p, ok: d.convertible, known }
        } else {
            let (p, ds) = self.prob(typed);
            let thai = en_to_th(typed);
            let known = self.det.th_dict.has(&thai) || self.corrector.as_ref().is_some_and(|c| c.has(&thai));
            AutoScore { p, ok: ds.last().is_some_and(|d| d.valid), known }
        }
    }
    /// Convert `typed` at its boundary with no key pressed (`auto_rule`, then the scores).
    fn auto_now(&self, typed: &str) -> bool {
        self.auto_rule(typed).is_some_and(|r| r.admits(self.auto_score(typed), self.thai_active))
    }
    /// The real-word row for the word before `typed` (the word Space just finished, not in `line` yet): its next word is
    /// known now. When `typed` ends in punctuation, its run ends there, and `typed` itself is checked on its left alone;
    /// the bigger gain wins. None when neither clears its margin (`RealWords::check`).
    fn real_word_row(&self, typed: &str) -> Option<BubbleItem> {
        if !self.opts.typo_suggestions || self.real_words.is_none() || self.en_bigrams.is_none() { return None }
        let n = self.line.len();
        let (lead, post) = split_word(typed);
        let mut best: Option<(f64, BubbleItem)> = None;
        // the word before: same run as `typed` when one space is all that is between them
        if let (Some(next), Some(c)) = (lead, self.line.last()) {
            if n > self.line_start && c.after() == " " && c.as_typed() && !c.rev && split_word(&c.orig) == (Some(c.orig.as_str()), "") {
                if let Some((gain, word)) = self.real_word(n - 1, &c.orig, Some(next)) {
                    best = Some((gain, BubbleItem { label: word.clone(), kind: BubbleKind::RealWord { back: 1, typed: c.orig.clone(), word } }));
                }
            }
        }
        // `typed` itself, when punctuation ends its run (not a compound or a digit: `form-based`, `form2`)
        if let Some(w) = lead.filter(|_| post.starts_with([',', '.', ';', ':', '!', '?', ')', '"', '\u{201D}']) && !post.contains(|c: char| c.is_alphanumeric())) {
            if let Some((gain, fix)) = self.real_word(n, w, None) {
                if best.as_ref().is_none_or(|b| gain > b.0) {
                    let word = format!("{fix}{post}");
                    best = Some((gain, BubbleItem { label: word.clone(), kind: BubbleKind::RealWord { back: 0, typed: typed.to_string(), word } }));
                }
            }
        }
        best.map(|b| b.1)
    }
    /// The real-word fix of `w`, the word at `line[j]` (`j` = `line.len()` for the word being finished), between the
    /// word before it in its run and `next`: the gain and the fix, or None. A capital is a name unless the word starts
    /// the line or a sentence; a word in capitals and a don't-translate word are left alone.
    fn real_word(&self, j: usize, w: &str, next: Option<&str>) -> Option<(f64, String)> {
        let (rw, bg) = (self.real_words.as_ref()?, self.en_bigrams.as_ref()?);
        if self.blocked(w) { return None }
        let before = j.checked_sub(1).filter(|&i| i >= self.line_start).and_then(|i| self.line.get(i));
        // the word before is in the run when one space separates them and it is a plain English word as shown
        let prev = before.filter(|c| c.after() == " " && !c.rev).and_then(|c| match split_word(c.shown()) { (Some(p), "") => Some(p), _ => None });
        let start = before.is_none_or(|c| c.after().contains('\n') || c.shown().ends_with(['.', '!', '?', ':', '"', '\u{201C}', '(']));
        let mut cs = w.chars();
        let first_upper = cs.next().is_some_and(|c| c.is_ascii_uppercase());
        if cs.any(|c| c.is_ascii_uppercase()) || first_upper && !start { return None }
        rw.check(bg, prev, w, next).map(|f| (f.gain, f.word))
    }
    /// Apply a real-word row, if the word it was made for is still on screen as it was: the words from it to the caret
    /// are retyped with it replaced. The last word carries the undo (`with_prev`), so Undo puts the typed word back.
    fn apply_real_word(&mut self, back: usize, typed: &str, word: String, acts: &mut Vec<Action>) -> bool {
        let n = self.line.len();
        if !self.word.is_empty() || n < back + 1 || n - 1 - back < self.line_start { return false }
        let j = n - 1 - back;
        if !self.line[j].as_typed() || self.line[j].rev || self.line[j].orig != typed { return false }
        if self.line[j + 1..].iter().any(|c| c.rev || !c.as_typed()) { return false }
        let (mut old, mut ins) = (String::new(), String::new());
        for (i, c) in self.line[j..].iter().enumerate() {
            old += c.shown(); old += &c.after();
            ins += if i == 0 { word.as_str() } else { c.shown() }; ins += &c.after();
        }
        acts.push(self.replace(&old, &ins, None));
        self.line[j].converted = Some(word); self.line[j].with_prev = 0;
        if back > 0 { if let Some(c) = self.line.last_mut() { c.converted = Some(c.orig.clone()); c.with_prev = back; } }
        true
    }
    /// Enter: a new line starts. Only the last word is kept (so the bubble / Tab can still apply to it); contexts and
    /// the reverse lookback start after it.
    fn new_line(&mut self) {
        // the finished line goes to the predictor before its last words are kept for the bubble
        self.learn_line();
        // keep the finished line's last few words (a pending ConvertPrev may span up to 4); contexts start after them
        let n = self.line.len().saturating_sub(4); self.line.drain(..n); self.line_start = self.line.len();
        self.line_learned = false;
    }
    /// Reverse: flip the last committed word and the `k` before it (as they are on screen) to the typed English.
    fn flip_prev(&mut self, k: usize, acts: &mut Vec<Action>) {
        if !self.word.is_empty() || self.line.len() < k + 1 { return }
        let start = self.line.len() - 1 - k;
        let (mut old, mut ins) = (String::new(), String::new());
        for c in &self.line[start..] { if c.converted.is_some() || !c.rev { return } old += &c.orig; old += &c.after(); ins += &c.typed; ins += &c.after(); }
        acts.push(self.replace(&old, &ins, None));
        for c in &mut self.line[start..] { c.converted = Some(c.typed.clone()); }
        if let Some(c) = self.line.last_mut() { c.with_prev = k; }
    }
    /// The last committed word as it is on screen, plus its boundary.
    fn last_on_screen(&self) -> Option<(String, &Committed)> {
        let c = self.line.last()?; if !self.word.is_empty() { return None }
        Some((format!("{}{}", c.shown(), c.after()), c))
    }
    /// The buffer `typed` was just replaced mid-word by `converted`: record it with no boundary, so the next Tab /
    /// Undo / Guess measure from it instead of from the word before it.
    fn commit_glued(&mut self, typed: String, converted: String, with_prev: usize) {
        let orig = self.screen_of(&typed);
        self.line.push(Committed { orig, typed, converted: Some(converted), boundary: None, rev: self.thai_active, with_prev, extra: String::new(), learned: false, auto: false });
        self.word.clear(); self.live_streak = 0;
    }
    /// What Guess turns `typed` into: the English keys (reverse), else the Thai reading or its top typo correction.
    fn guess_target(&self, typed: &str, rev: bool) -> String {
        if rev { return self.rev_target(typed) }
        let base = en_to_th(typed);
        match self.corrector.as_ref().map(|c| c.suggest(&base, 3, &self.det.thai)) {
            Some(cor) if !cor.in_dict && !cor.suggestions.is_empty() => cor.suggestions[0].word.clone(),
            _ => base,
        }
    }
    /// Forward words before the anchor join a Guess only when their Thai reading is a dictionary word.
    fn guess_joins(&self, c: &Committed, rev: bool) -> bool {
        c.converted.is_none() && c.rev == rev && !self.blocked(&c.typed)
            && (rev || self.corrector.as_ref().is_some_and(|cc| cc.has(&en_to_th(&c.typed))))
    }
    /// The anchor (the buffer, else the last committed word) must look convertible; plain English proposes nothing.
    fn guess_anchor_ok(&self, typed: &str, rev: bool) -> bool {
        if self.blocked(typed) { return false }
        if rev { return true }
        let (p, ds) = self.prob(typed);
        ds.last().is_some_and(|d| d.valid) && (p > self.opts.suggest_band || self.corrector.as_ref().is_some_and(|c| c.has(&en_to_th(typed))))
    }
    /// Propose converting the buffer (or the last word) plus the consecutive same-layout words before it on the line.
    fn guess(&self) -> Option<BubbleItem> {
        let rev = self.thai_active;
        let typed = (!self.word.is_empty()).then(|| self.word.clone());
        let anchor_ok = match &typed {
            Some(t) => self.guess_anchor_ok(t, rev),
            None => self.line.last().is_some_and(|c| c.converted.is_none() && c.rev == rev && self.guess_anchor_ok(&c.typed, rev)),
        };
        if !anchor_ok { return None }
        // committed words included; without a buffer the last committed word is the anchor
        let mut k = usize::from(typed.is_none());
        while k < 8 && k < self.line.len() {
            let c = &self.line[self.line.len() - 1 - k];
            // the phrase stays on one line
            if c.after().contains('\n') || !self.guess_joins(c, rev) { break }
            k += 1;
        }
        let start = self.line.len() - k;
        let mut targets: Vec<String> = self.line[start..].iter().map(|c| self.guess_target(&c.typed, rev)).collect();
        let mut label = String::new();
        for (c, t) in self.line[start..].iter().zip(&targets) { label += t; label += &c.after(); }
        if let Some(t) = &typed { let g = self.guess_target(t, rev); label += &g; targets.push(g); }
        let label = label.trim_end().to_string();
        (!label.is_empty()).then(|| BubbleItem { label, kind: BubbleKind::Guess { k, typed, targets } })
    }
    /// Apply a Guess proposal, if the text it was made for is still what is on screen. The words are committed as
    /// converted to what was inserted, so Undo restores the whole phrase.
    fn apply_guess(&mut self, k: usize, typed: Option<String>, targets: Vec<String>, acts: &mut Vec<Action>) {
        if self.word != typed.as_deref().unwrap_or("") || self.line.len() < k { return }
        let start = self.line.len() - k;
        if self.line[start..].iter().any(|c| c.converted.is_some()) { return }
        let rev = self.thai_active;
        if !rev { let a = typed.clone().unwrap_or_else(|| self.line[self.line.len() - 1].typed.clone()); self.feedback(&a, Feedback::Retype); } // forward only
        let (mut old, mut ins) = (String::new(), String::new());
        for (c, t) in self.line[start..].iter().zip(&targets) { old += &c.orig; old += &c.after(); ins += t; ins += &c.after(); }
        if let Some(t) = &typed { old += &self.screen_of(t); ins += &targets[k]; }
        acts.push(self.replace(&old, &ins, None));
        for (c, t) in self.line[start..].iter_mut().zip(&targets) { c.converted = Some(t.clone()); }
        if let Some(t) = typed { self.commit_glued(t, targets[k].clone(), k); }
        else if let Some(c) = self.line.last_mut() { c.with_prev = k - 1; }
    }
    fn on_hotkey(&mut self, h: Hotkey) -> Outcome {
        // a row picked (⌃⌥1-3, Tab+digit, a click) while a Tab cycle has another one in the text
        if let (Hotkey::Accept(i), true) = (h, self.cycle.is_some()) { return self.cycle_pick(i) }
        self.tab_pending = false;
        let mut acts = vec![];
        match h {
            Hotkey::Undo => {
                let Some((shown, c)) = self.last_on_screen() else { return Outcome { swallow: true, actions: acts } };
                let c = c.clone(); if c.converted.is_none() { return Outcome { swallow: true, actions: acts } }
                // an automatic conversion the user took back: never again for this word (the bubble still offers it)
                if c.auto { if let Some(k) = normalize_word(&c.typed) { if self.auto_undone.insert(k) { self.prefs_dirty = true } } }
                if c.with_prev > 0 && self.line.len() > c.with_prev {
                    let start = self.line.len() - 1 - c.with_prev;
                    let (mut old, mut ins) = (String::new(), String::new());
                    for pc in &self.line[start..self.line.len() - 1] { old += pc.shown(); old += &pc.after(); ins += &pc.orig; ins += &pc.after(); }
                    acts.push(self.replace(&format!("{old}{shown}"), &format!("{ins}{}{}", c.orig, c.after()), None));
                    let end = self.line.len() - 1; for pc in &mut self.line[start..end] { pc.converted = None; }
                } else {
                    acts.push(self.replace(&shown, &format!("{}{}", c.orig, c.after()), None));
                }
                // a word "converted" to itself only carries the undo of a real-word fix before it: nothing to learn
                self.line.pop(); if !c.rev && c.converted.as_deref() != Some(c.orig.as_str()) { self.feedback(&c.typed, Feedback::Undo); }
                // a word converted mid-word (Guess on the buffer) is still being typed: it is the buffer again
                if c.boundary.is_none() && c.extra.is_empty() { self.word = c.typed; }
                else { self.line.push(Committed { converted: None, with_prev: 0, auto: false, ..c }); }
                self.show(vec![], &mut acts);
            }
            Hotkey::ForceConvert => {
                if !self.word.is_empty() {
                    let typed = std::mem::take(&mut self.word);
                    let (shown, target) = if self.thai_active { (en_to_th(&typed), typed.clone()) } else { (typed.clone(), en_to_th(&typed)) };
                    acts.push(self.replace(&shown, &target, None));
                    if !self.thai_active { self.feedback(&typed, Feedback::Retype); } // personal model: forward only
                    self.commit_glued(typed, target, 0);
                } else if let Some((shown, c)) = self.last_on_screen() {
                    let c = c.clone(); if c.converted.is_some() { return Outcome { swallow: true, actions: acts } }
                    let target = if c.rev { self.rev_target(&c.typed) } else { en_to_th(&c.typed) };
                    acts.push(self.replace(&shown, &format!("{target}{}", c.after()), None));
                    self.line.pop(); if !c.rev { self.feedback(&c.typed, Feedback::Retype); }
                    self.line.push(Committed { converted: Some(target), auto: false, ..c });
                }
                self.show(vec![], &mut acts);
            }
            Hotkey::Guess => {
                let item = self.guess();
                self.show(item.into_iter().collect(), &mut acts);
            }
            Hotkey::Accept(i) => {
                let how = std::mem::take(&mut self.pick);
                let Some(item) = self.bubble.get(i).cloned() else { return Outcome::pass() };
                // what the user picked, which is what the log is for; the guards below may still turn down a row that
                // went stale, and Convert / UndoConversion hand off to their own hotkey and never reach the end
                self.rank.picked(i, how);
                match item.kind {
                    BubbleKind::Live { typed, thai, prev } => {
                        if !self.live_current(&typed, prev) { return Outcome::pass() }
                        // replace the typed prefix (and, for a reverse phrase, the words before it); the rest of the
                        // word arrives in the new layout (input source switched)
                        let start = self.line.len() - prev;
                        let (mut old, mut ins) = (String::new(), String::new());
                        for c in &self.line[start..] { old += c.shown(); old += &c.after(); ins += &c.typed; ins += &c.after(); }
                        for c in &mut self.line[start..] { c.converted = Some(c.typed.clone()); }
                        acts.push(self.replace(&format!("{old}{}", self.screen_of(&typed)), &format!("{ins}{thai}"), None));
                        self.commit_glued(typed, thai, prev);
                    }
                    BubbleKind::UndoConversion => return self.on_hotkey(Hotkey::Undo),
                    BubbleKind::Convert { .. } => return self.on_hotkey(Hotkey::ForceConvert),
                    BubbleKind::ConvertPrev { k } => self.flip_prev(k, &mut acts),
                    BubbleKind::Guess { k, typed, targets } => self.apply_guess(k, typed, targets, &mut acts),
                    BubbleKind::Rewrite(row) => return self.accept_rewrite(row),
                    BubbleKind::Complete { typed, insert } => {
                        if self.word != typed { return Outcome::pass() }
                        acts.push(self.replace(&self.screen_of(&typed), &insert, None));
                        self.commit_glued(typed, insert, 0);
                    }
                    BubbleKind::Typo { word } => if !self.word.is_empty() {
                        let typed = self.word.clone();
                        acts.push(self.replace(&self.screen_of(&typed), &word, None));
                        self.commit_glued(typed, word, 0);
                    } else if let Some((shown, c)) = self.last_on_screen() {
                        let c = c.clone();
                        acts.push(self.replace(&shown, &format!("{word}{}", c.after()), None));
                        self.line.pop(); self.line.push(Committed { converted: Some(word), auto: false, ..c });
                    },
                    BubbleKind::RealWord { back, typed, word } => if !self.apply_real_word(back, &typed, word, &mut acts) { return Outcome::pass() },
                }
                self.show(vec![], &mut acts);
            }
            Hotkey::Dismiss => { self.dismiss(&mut acts); return Outcome { swallow: false, actions: acts } }
            Hotkey::Rate(i, up) => {
                let Some(key) = self.bubble.get(i).and_then(BubbleItem::rated_word).and_then(normalize_word) else { return Outcome { swallow: true, actions: acts } };
                let changed = if up { self.offer_last.remove(&key) } else { self.offer_last.insert(key) };
                // the bubble up now takes the new order too: down, the conversion moves behind the others and Tab
                // applies what is first now; up, it is back in front
                if changed { self.prefs_dirty = true; let items = self.shown.clone(); self.show_candidates(items, &mut acts); }
            }
            Hotkey::Rewrite => return self.start_rewrite(),
            Hotkey::TogglePause => unreachable!(),
        }
        Outcome { swallow: true, actions: acts }
    }
    /// Some row on the bubble applies a fix (a notice only closes it).
    fn offers_fix(&self) -> bool { self.bubble.iter().any(|b| !matches!(b.kind, BubbleKind::Rewrite(RewriteRow::Notice))) }
    fn rewriting(&self) -> bool { self.capturing.is_some() || matches!(self.bubble.first(), Some(BubbleItem { kind: BubbleKind::Rewrite(_), .. })) }
    /// Keys a rewrite session survives. Anything else ends it first; unlike suggestions, Space/Enter/Backspace too,
    /// because the selection the rows refer to has just been edited.
    fn rewrite_keeps(&self, k: &Key) -> bool {
        match k {
            // holding the hotkey autorepeats: while capturing that is a no-op, not a restart
            Key::Hotkey(Hotkey::Rewrite) => self.capturing.is_some(),
            Key::SelectPrev | Key::SelectNext | Key::Esc | Key::Hotkey(Hotkey::Accept(_) | Hotkey::Dismiss | Hotkey::Rate(..)) => self.bubble_visible(),
            Key::Boundary(Boundary::Enter) => (self.fixing || self.in_rail()) && self.bubble_visible(),
            Key::Boundary(Boundary::Space) | Key::TabBack => self.rail == Rail::Tab && self.bubble_visible(),
            Key::Arrow(_) => self.bubble_visible() && self.is_arrow_key(k),
            _ => false,
        }
    }
    fn mint(&mut self) -> ReqId { self.last_req = self.last_req.next(); self.last_req }
    /// Read the selection first: what is offered depends on it. The line is kept, as the word before the caret is what
    /// gets offered when nothing is selected; any key while capturing still resets it.
    fn start_rewrite(&mut self) -> Outcome {
        if self.capturing.is_some() { return Outcome { swallow: true, actions: vec![] } }
        let mut a = vec![]; self.show(vec![], &mut a); self.tab = TabChord::Up;
        let id = self.mint(); self.capturing = Some(id);
        // Finish sentence locally is looked for only when it is switched on
        let tag = if self.rewrite.enabled && self.rewrite.local_finish { self.rewrite.local_model.clone() } else { String::new() };
        a.push(Action::Rewrite(Job::Capture(id, tag)));
        Outcome { swallow: true, actions: a }
    }
    fn accept_rewrite(&mut self, r: RewriteRow) -> Outcome {
        let mut a = vec![];
        match r {
            RewriteRow::Preset(preset, text) => {
                // Enter while it runs is the user confirming, not a newline
                let label = if preset == Preset::Finish { "Finishing locally…" } else { rewrite::REWRITING };
                let id = self.mint(); self.show(vec![row(label, RewriteRow::Busy(id))], &mut a); self.fixing = true;
                a.push(Action::Rewrite(Job::Run(Run { req: id, preset, text, cfg: self.rewrite.clone() })));
            }
            RewriteRow::Busy(_) => {}
            RewriteRow::Result(text) | RewriteRow::Fixed(_, text) | RewriteRow::Swap(_, text) => { self.show(vec![], &mut a); a.push(Action::Rewrite(Job::Paste(text))) }
            RewriteRow::Notice => self.show(vec![], &mut a),
        }
        Outcome { swallow: true, actions: a }
    }
    /// ⌃⌥R with nothing selected: the rows for the word before the caret, the buffer or else the last word on the
    /// line. None when there is no such word.
    fn word_options(&self) -> Option<Vec<BubbleItem>> {
        let at = self.line.len();
        if !self.word.is_empty() { return Some(self.word_rows(&self.text_before(at), &self.word, self.thai_active, self.word_before(at))) }
        let c = self.line.last().filter(|_| self.line.len() > self.line_start)?;
        // a converted word's other layout is its undo
        if c.converted.is_some() { return Some(vec![BubbleItem { label: c.orig.clone(), kind: BubbleKind::UndoConversion }]) }
        Some(self.word_rows(&self.text_before(at - 1), &c.typed, c.rev, self.word_before(at - 1)))
    }
    /// The conversion of `typed` (keys typed in the `rev` direction) when it looks meant, and the spelling fixes of the
    /// word as it is and as converted, in the order the boundary bubble uses. A reverse conversion clears a high bar,
    /// so the Thai on screen is not offered fixed next to it; a forward one keeps the English spelling in reach.
    fn word_rows(&self, before: &str, typed: &str, rev: bool, prev: Option<String>) -> Vec<BubbleItem> {
        let (screen, target) = if rev { (en_to_th(typed), self.rev_target(typed)) } else { (typed.to_string(), en_to_th(typed)) };
        let fixes = |text: &str, thai: bool| if thai { self.typo_items(text, prev.as_deref()) } else { self.en_items(before, text, prev.as_deref()) };
        let converts = if rev { self.rev_wanted(typed) || { let (p, ok) = self.rev_prob(typed); ok && p > self.opts.rev_prev } } else { self.guess_anchor_ok(typed, false) };
        let here = if rev && converts { vec![] } else { fixes(&screen, rev) };
        if !converts { return here.into_iter().take(3).collect() }
        let mut rows = vec![BubbleItem { label: target.clone(), kind: BubbleKind::Convert { typed: typed.to_string(), thai: target.clone() } }];
        rows.extend(here.first().cloned());
        rows.extend(fixes(&target, !rev).into_iter().filter(|t| t.label != target));
        rows.extend(here.into_iter().skip(1));
        rows.truncate(3);
        rows
    }
    /// Rows for selected text: the local fixes, then the AI presets when they can run. A notice when there is nothing.
    /// The cloud presets need a stored key (`has_key`), *Finish sentence locally* a ready local model (`local`): a
    /// preset that cannot run is left out rather than offered to fail.
    fn selection_offer(&self, text: &str, has_key: bool, local: bool) -> Vec<BubbleItem> {
        let mut rows = self.selection_rows(text);
        if self.rewrite.enabled {
            rows.extend(Preset::ALL.into_iter().filter(|p| if *p == Preset::Finish { local } else { has_key })
                .map(|p| row(p.label(), RewriteRow::Preset(p, text.to_string()))));
        }
        if rows.is_empty() { rows.push(row(rewrite::NO_SUGGESTIONS, RewriteRow::Notice)) }
        rows
    }
    /// The selection's words typed on the wrong layout flipped, the whole selection re-typed on the other layout, and
    /// the selection with its spelling fixed, each when it changes something. Each row pastes its whole text over the
    /// selection. The whole swap is always there, gibberish or not (the detector may not know the words, or the user
    /// may want keys they mistyped back): right after a flip the detector is sure of, else after the spelling fix.
    fn selection_rows(&self, text: &str) -> Vec<BubbleItem> {
        let swap = swap_layout(text).map(|t| { let lang = lang_of(&t); row(&self.rewrite_label(&t), RewriteRow::Swap(lang, t)) });
        if text.chars().count() > SELECTION_LOCAL_MAX { return swap.into_iter().collect() }
        let spans = word_spans(text);
        let flips = self.selection_flips(text, &spans);
        let converted = splice(text, &spans, flips.iter().map(|f| f.as_ref().map(|(w, _)| w.clone())).collect());
        // the language the flipped words become: Thai unless every flip is the reverse one, back to English keys
        let lang = if flips.iter().flatten().all(|(_, rev)| *rev) { InputLang::Latin } else { InputLang::Thai };
        let mut out: Vec<(Reason, String)> = vec![];
        for (why, t) in [(Reason::Layout(lang), converted), (Reason::Typo, self.fix_selection(text, &spans, &flips))] {
            if let Some(t) = t.filter(|t| !out.iter().any(|(_, o)| o == t)) { out.push((why, t)) }
        }
        let sure = matches!(out.first(), Some((Reason::Layout(_), _)));
        let mut rows: Vec<BubbleItem> = out.into_iter().map(|(why, t)| row(&self.rewrite_label(&t), RewriteRow::Fixed(why, t))).collect();
        if let Some(swap) = swap.filter(|s| !rows.iter().any(|r| matches!(&r.kind, BubbleKind::Rewrite(RewriteRow::Fixed(_, t)) if Some(t) == s_text(s)))) {
            rows.insert(if sure { 1 } else { rows.len() }, swap);
        }
        rows
    }
    /// A rewrite row's label: its text, cut to fit a rail button when the bubble is a rail (`BubbleLayout`), else to a
    /// preview. Tab still pastes the whole text.
    fn rewrite_label(&self, text: &str) -> String {
        rewrite::preview(text, if self.opts.bubble == BubbleLayout::Horizontal { rewrite::RAIL_PREVIEW_CHARS } else { rewrite::PREVIEW_CHARS })
    }
    /// Each word typed on the wrong layout, flipped, and whether that is the reverse direction: English keys that read
    /// as Thai, and Thai that reads as English keys. Each direction scores its words as one line.
    fn selection_flips(&self, text: &str, spans: &[(usize, usize)]) -> Vec<Option<(String, bool)>> {
        let words: Vec<&str> = spans.iter().map(|&(a, b)| &text[a..b]).collect();
        let mut to: Vec<Option<(String, bool)>> = vec![None; words.len()];
        let fwd: Vec<usize> = (0..words.len()).filter(|&i| words[i].is_ascii() && words[i].chars().any(|c| c.is_ascii_alphabetic())).collect();
        if !fwd.is_empty() {
            let ds = self.det.decide_line(&fwd.iter().map(|&i| words[i]).collect::<Vec<_>>());
            for ((&i, d), p) in fwd.iter().zip(&ds).zip(self.personal.line_probs(&ds)) {
                if d.valid && !self.blocked(words[i]) && !self.keeps_english(words[i]) && p > self.band(&d.candidate, self.opts.suggest_band) { to[i] = Some((d.candidate.clone(), false)) }
            }
        }
        let rev: Vec<(usize, String)> = (0..words.len()).filter(|&i| lang_of(words[i]) == InputLang::Thai).filter_map(|i| Some((i, th_text_to_keys(words[i])?))).collect();
        if let (Some(r), false) = (&self.rev, rev.is_empty()) {
            let ds = r.decide_line(&self.det, &rev.iter().map(|(_, k)| k.as_str()).collect::<Vec<_>>());
            for (((i, keys), d), p) in rev.iter().zip(&ds).zip(r.line_probs(&ds)) {
                if d.convertible && !self.blocked(keys) && p > self.opts.rev_prev { to[*i] = Some((keys.clone(), true)) }
            }
        }
        to
    }
    /// Spelling fixes, word by word: the Thai corrector for Thai runs, the spell checker for English words until
    /// `SPELL_BUDGET` is spent. Words that flip in reverse are English, so their Thai reading is left alone (see
    /// `word_rows`).
    fn fix_selection(&self, text: &str, spans: &[(usize, usize)], flips: &[Option<(String, bool)>]) -> Option<String> {
        if !self.opts.typo_suggestions { return None }
        let deadline = Instant::now() + SPELL_BUDGET;
        let to = spans.iter().zip(flips).map(|(&(a, b), f)| { let w = &text[a..b];
            if matches!(f, Some((_, true))) { None }
            else if lang_of(w) == InputLang::Thai { self.fix_thai(w) }
            else if Instant::now() < deadline { self.en_items(spell_context(&text[..a]), w, None).into_iter().next().map(|i| i.label) }
            else { None } }).collect();
        splice(text, spans, to)
    }
    /// A Thai run with the typos the corrector is sure of fixed. It judges about a word at a time, so when the whole run
    /// is not fixed, windows of up to three pieces that hold a piece the dictionary lacks are, widest first; windows of
    /// known words only are left alone, as the corrector "fixes" correct text there.
    fn fix_thai(&self, run: &str) -> Option<String> {
        let c = self.corrector.as_ref()?;
        let fix = |w: &str| { let r = c.suggest(w, 1, &self.det.thai); (!r.in_dict && r.keep_confidence < TYPO_KEEP).then(|| r.suggestions.into_iter().next().map(|s| s.word)).flatten() };
        if let Some(w) = fix(run) { return Some(w) }
        let segs = self.det.th_dict.segment(run);
        let (mut out, mut i, mut changed) = (String::new(), 0, false);
        while i < segs.len() {
            let unknown = |n: usize| segs[i..i + n].iter().any(|w| !self.det.th_dict.has(w));
            match (1..=3).rev().filter(|&n| i + n <= segs.len() && n < segs.len() && unknown(n)).find_map(|n| Some((n, fix(&segs[i..i + n].concat())?))) {
                Some((n, w)) => { out += &w; i += n; changed = true }
                None => { out += segs[i]; i += 1 }
            }
        }
        changed.then_some(out)
    }
    /// A rewrite worker answer. Stale answers (cancelled or superseded) change nothing.
    pub fn on_reply(&mut self, r: Reply) -> Vec<Action> { let mut a = self.on_reply_inner(r); self.space_hint(&mut a); a }
    fn on_reply_inner(&mut self, r: Reply) -> Vec<Action> {
        if self.off { return vec![] }
        let mut a = vec![];
        match r {
            Reply::Captured { id, sel, has_key, local } if self.capturing == Some(id) => {
                self.capturing = None;
                let rows = match sel {
                    // pasting over the selection edits text the line does not track. The Tab that opened the rows
                    // may still be down: it stays Spent, so its repeats and its release apply nothing (only a fresh
                    // Tab, Enter, an arrow or a click confirms a row)
                    Captured::Text(t) if !t.trim().is_empty() => { let tab = self.tab; self.reset(); self.tab = tab; self.selection_offer(&t, has_key, local) }
                    Captured::Text(_) | Captured::NoSelection => match self.word_options() {
                        Some(rows) if !rows.is_empty() => rows,
                        Some(_) => vec![row(rewrite::NO_SUGGESTIONS, RewriteRow::Notice)],
                        None => vec![row(rewrite::NO_SELECTION, RewriteRow::Notice)],
                    },
                    Captured::Secure => vec![],
                };
                self.show(rows, &mut a);
                self.fixing = self.offers_fix();
            }
            Reply::Rewritten(id, res) if matches!(self.bubble.first(), Some(BubbleItem { kind: BubbleKind::Rewrite(RewriteRow::Busy(b)), .. }) if *b == id) => {
                let r = match res { Ok(t) => row(&self.rewrite_label(&t), RewriteRow::Result(t)), Err(f) => row(&f.message(), RewriteRow::Notice) };
                self.show(vec![r], &mut a);
                self.fixing = self.offers_fix();
            }
            _ => {}
        }
        a
    }
}
fn row(label: &str, r: RewriteRow) -> BubbleItem { BubbleItem { label: label.to_string(), kind: BubbleKind::Rewrite(r) } }
/// Longest selection the local rows look at, on the thread that also takes the keys. The Thai corrector needs about
/// 2 ms for this much text.
const SELECTION_LOCAL_MAX: usize = 300;
/// Time the spell checker gets for a selection: about 0.15 ms per right word, 2 to 8 ms per misspelled one (macOS,
/// measured in `completion_cost`), so a typo-heavy selection is fixed only up to here.
const SPELL_BUDGET: Duration = Duration::from_millis(25);
/// Corrector suggestions the Thai typo rows are ranked from.
const TYPO_GUESSES: usize = 10;
/// The corrector replaces a Thai word when it would keep it with less confidence than this. In samples, correct runs
/// score 0.99 and up and runs with a typo 0.35 to 0.71.
const TYPO_KEEP: f64 = 0.9;
/// Byte spans of the non-whitespace runs in `text`.
fn word_spans(text: &str) -> Vec<(usize, usize)> {
    let (mut v, mut start) = (vec![], None);
    for (i, c) in text.char_indices() { match (c.is_whitespace(), start) { (false, None) => start = Some(i), (true, Some(s)) => { v.push((s, i)); start = None } _ => {} } }
    if let Some(s) = start { v.push((s, text.len())) }
    v
}
/// `text` re-typed on the other keyboard layout, word by word: a Thai word as the US keys that type it on Kedmanee,
/// anything else as the Thai those keys type (`l;ylfu` and `สวัสดี` swap into each other). Every character that has a
/// key on the other layout is swapped, so gibberish swaps too; None when there is no letter of either script (numbers
/// and punctuation alone are not text typed on the wrong layout).
fn swap_layout(text: &str) -> Option<String> {
    if layout_of(text).is_none() { return None }
    let spans = word_spans(text);
    let to = spans.iter().map(|&(a, b)| { let w = &text[a..b];
        Some(if lang_of(w) == InputLang::Thai { w.chars().map(|c| *th_to_en_map().get(&c).unwrap_or(&c)).collect() } else { en_to_th(w) }) }).collect();
    splice(text, &spans, to)
}
/// The text a swap row pastes.
fn s_text(r: &BubbleItem) -> Option<&String> { match &r.kind { BubbleKind::Rewrite(RewriteRow::Swap(_, t)) => Some(t), _ => None } }
/// `text` with the words at `spans` replaced where `to` has a replacement; None when that changes nothing.
fn splice(text: &str, spans: &[(usize, usize)], to: Vec<Option<String>>) -> Option<String> {
    let (mut out, mut at) = (String::new(), 0);
    for (&(a, b), t) in spans.iter().zip(to) { out += &text[at..a]; out += t.as_deref().unwrap_or(&text[a..b]); at = b; }
    out += &text[at..];
    (out != text).then_some(out)
}

/// An engine with no model data at all, for tests outside this module (it exercises only the off-app / settings paths,
/// which need no detector). The model-free sibling of the tests' `bare_engine`.
#[cfg(test)]
pub(crate) fn bare_engine_for_test() -> Engine {
    let lr = |n: usize| typethai_core::classifier::Lr { w: vec![0.0; n], b: 0.0, mu: vec![0.0; n], sd: vec![1.0; n] };
    let flip = typethai_core::classifier::FlipModel { stage1: lr(29), stage2: lr(38), threshold: 0.0, names: vec![] };
    let det = Detector {
        thai: typethai_core::ngram::Ngram::default(), english: typethai_core::ngram::Ngram::default(),
        th_dict: Arc::new(typethai_core::dict::Dict::new(std::iter::empty::<String>())),
        en_words: Arc::new(Default::default()),
        brands: Default::default(), collapse: false, params: typethai_core::detector::Params::default(),
    };
    Engine::new(det, PersonalModel::new(flip, None, typethai_core::personal::DEFAULT_PERSONAL), None, Options::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use typethai_core::{personal::DEFAULT_PERSONAL, ModelFiles};
    /// The unpacked model dir in the tree, else the `.ttm` in `TYPETHAI_MODEL`.
    fn model() -> Option<ModelFiles> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../data/model");
        if p.join("model.json").exists() { return Some(ModelFiles::load_json_dir(&p).unwrap()) }
        if let Some(t) = std::env::var_os("TYPETHAI_MODEL") { return Some(ModelFiles::load(std::path::Path::new(&t)).unwrap()) }
        eprintln!("SKIP: no model files"); None
    }
    fn engine() -> Option<Engine> {
        let m = model()?;
        let mut e = Engine::new(m.learn_detector(), PersonalModel::new(m.classifier.clone(), None, DEFAULT_PERSONAL), None, Options::default());
        // most tests here apply with a Tab tap (`TabKey::Accept`, still a choice in Settings); the Tab-cycling tests pick the others
        e.rev = Some(Reverse::embedded()); e.opts.tab_key = TabKey::Accept; Some(e)
    }
    /// `engine()` with the typo corrector (Guess needs its dictionary).
    fn engine_typo() -> Option<Engine> {
        let m = model()?;
        let mut e = Engine::new(m.learn_detector(), PersonalModel::new(m.classifier.clone(), None, DEFAULT_PERSONAL), Some(m.corrector()), Options::default());
        e.rev = Some(Reverse::embedded()); e.opts.live = false; e.opts.tab_key = TabKey::Accept; Some(e)
    }
    /// Tab pressed and released, as one outcome (the press decides whether a tab is typed).
    fn tab(e: &mut Engine) -> Outcome { let mut o = e.on_key(Key::Tab); o.actions.extend(e.on_key(Key::TabUp).actions); o }
    fn typ(e: &mut Engine, s: &str) -> Vec<Outcome> {
        s.chars().map(|c| e.on_key(match c { ' ' => Key::Boundary(Boundary::Space), '\n' => Key::Boundary(Boundary::Enter), c => Key::Char(c) })).collect()
    }
    #[test] fn legacy_converts_thai_and_keeps_english() {
        let Some(mut e) = engine() else { return };
        e.opts.auto_convert = true; e.auto_safe = true;
        let o = typ(&mut e, "l;ylfu ");
        let last = o.last().unwrap(); assert!(last.swallow);
        assert_eq!(last.actions[0], Action::Replace { delete: 6, insert: "สวัสดี".into(), then: Some(Boundary::Space) });
        e.reset();
        let o = typ(&mut e, "hello world ");
        assert!(o.iter().all(|x| !x.swallow && !x.actions.iter().any(|a| matches!(a, Action::Replace { .. }))));
    }
    #[test] fn legacy_undo_restores_and_learns() {
        let Some(mut e) = engine() else { return };
        e.opts.auto_convert = true; e.auto_safe = true;
        typ(&mut e, "l;ylfu ");
        let o = e.on_key(Key::Hotkey(Hotkey::Undo));
        assert_eq!(o.actions[0], Action::Replace { delete: 7, insert: "l;ylfu ".into(), then: None });
        assert_eq!(e.personal.state.events, 1.0);
        // undo with nothing converted is a no-op
        let o = e.on_key(Key::Hotkey(Hotkey::Undo)); assert!(o.actions.is_empty());
    }
    #[test] fn reset_and_pause() {
        let Some(mut e) = engine() else { return };
        typ(&mut e, "l;yl"); e.on_key(Key::Nav); assert_eq!(e.buffer(), "");
        e.on_key(Key::Hotkey(Hotkey::TogglePause)); let o = typ(&mut e, "l;ylfu "); assert!(o.iter().all(|x| !x.swallow));
    }
    #[test] fn an_off_app_passes_every_key_through_and_shows_nothing() {
        let Some(mut e) = engine() else { return };
        assert!(e.set_app_off(true).is_empty(), "nothing was up");
        assert!(e.app_off());
        // l;ylfu + Space: no conversion, no live bubble, nothing swallowed
        for o in typ(&mut e, "l;ylfu ") {
            assert!(!o.swallow, "{:?}", o.actions);
            assert!(!o.actions.iter().any(|a| matches!(a, Action::Replace { .. } | Action::ShowBubble(_))), "{:?}", o.actions);
        }
        assert_eq!(e.buffer(), "");
        // hotkeys are not the engine's while off either: they reach the app
        for h in [Hotkey::ForceConvert, Hotkey::Undo, Hotkey::Guess, Hotkey::Accept(0), Hotkey::Rewrite] {
            let o = e.on_key(Key::Hotkey(h)); assert!(!o.swallow, "{h:?}"); assert!(o.actions.is_empty(), "{h:?} {:?}", o.actions);
        }
        // bubble keys are ordinary keys here too
        assert!(!e.is_bubble_key(&Key::Tab)); assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)));
        // the timer and the focus paths show nothing
        assert!(e.on_idle(Instant::now() + Duration::from_secs(5)).is_empty());
        assert!(e.on_focus(true).is_empty()); assert!(e.set_field(true).is_empty()); assert!(e.on_keystroke(Instant::now()).is_empty());
        assert!(!e.badge_shown());
        // and it is remembered: turning off again changes nothing
        assert!(e.set_app_off(true).is_empty());
    }
    #[test] fn turning_an_app_off_takes_the_bubble_and_preview_down() {
        let Some(mut e) = engine() else { return };
        assert_eq!(e.on_focus(true), vec![Action::Badge(true)]);
        let a = e.set_app_off(true);
        assert!(a.contains(&Action::Badge(false)), "{a:?}"); assert!(!e.badge_shown());
        // a bubble that is up goes too
        e.set_app_off(false);
        typ(&mut e, "l;ylfu "); assert!(e.bubble_visible());
        let a = e.set_app_off(true); assert!(a.contains(&Action::HideBubble), "{a:?}"); assert!(!e.bubble_visible());
    }
    #[test] fn turning_an_app_back_on_resumes_conversion() {
        let Some(mut e) = engine() else { return };
        e.set_app_off(true);
        for o in typ(&mut e, "l;ylfu ") { assert!(!o.actions.iter().any(|a| matches!(a, Action::Replace { .. }))); }
        e.set_app_off(false);
        assert!(!e.app_off());
        typ(&mut e, "l;ylfu "); assert!(e.bubble_visible(), "the live bubble is back");
        let o = tab(&mut e); assert!(o.swallow); assert!(o.actions.iter().any(|a| matches!(a, Action::Replace { .. })), "{:?}", o.actions);
    }
    #[test] fn selection_wraps() {
        let mut s = Selection::new(3); assert_eq!(s.idx, 0);
        assert_eq!(s.next(), 1); assert_eq!(s.next(), 2); assert_eq!(s.next(), 0);
        assert_eq!(s.prev(), 2); assert_eq!(s.prev(), 1);
        let mut one = Selection::new(1); assert_eq!(one.next(), 0); assert_eq!(one.prev(), 0);
        let mut none = Selection::new(0); assert_eq!(none.next(), 0);
    }
    #[test] fn lang_detection() { assert_eq!(lang_of("สวัสดี "), InputLang::Thai); assert_eq!(lang_of("l;ylfu "), InputLang::Latin); }
    fn bubble_items(o: &Outcome) -> Option<&Vec<BubbleItem>> { o.actions.iter().find_map(|a| if let Action::ShowBubble(v) = a { Some(v) } else { None }) }
    #[test] fn bubble_keys_pass_through_without_bubble() {
        let Some(mut e) = engine() else { return };
        typ(&mut e, "hello");
        for k in [Key::SelectPrev, Key::SelectNext, Key::Esc] { let o = e.on_key(k); assert!(!o.swallow); }
        assert_eq!(e.buffer(), ""); // shift+arrows / esc reset the word like other navigation
        // Tab without a bubble is a normal boundary, held until released (Tab+R) and then typed
        typ(&mut e, "hello"); let o = tab(&mut e); assert!(types_only_a_tab(&o), "{:?}", o.actions); assert!(!e.bubble_visible());
    }
    #[test] fn legacy_tab_converts_as_boundary_when_no_bubble() {
        let Some(mut e) = engine() else { return };
        e.opts.auto_convert = true; e.auto_safe = true;
        e.opts.live = false;
        typ(&mut e, "l;ylfu"); let o = tab(&mut e);
        assert!(o.swallow); assert_eq!(o.actions[0], Action::Replace { delete: 6, insert: "สวัสดี".into(), then: Some(Boundary::Tab) });
        assert!(o.actions.contains(&Action::SwitchInput(InputLang::Thai)));
    }
    #[test] fn legacy_bubble_navigation_and_tab_apply() {
        let Some(mut e) = engine() else { return };
        e.opts.auto_convert = true; e.auto_safe = true;
        e.opts.live = false;
        let o = typ(&mut e, "l;ylfu "); let last = o.last().unwrap();
        assert!(last.actions.contains(&Action::SwitchInput(InputLang::Thai)));
        let n = bubble_items(last).expect("bubble").len(); assert!(e.bubble_visible()); assert_eq!(e.selected(), 0);
        // shift+down moves (swallowed), wraps; shift+up back
        let o = e.on_key(Key::SelectNext); assert!(o.swallow); assert_eq!(o.actions, vec![Action::Select(1 % n)]);
        let o = e.on_key(Key::SelectPrev); assert!(o.swallow); assert_eq!(o.actions, vec![Action::Select(0)]);
        let o = e.on_key(Key::SelectPrev); assert_eq!(o.actions, vec![Action::Select(n - 1)]);
        for _ in 0..(n - 1) { e.on_key(Key::SelectPrev); } assert_eq!(e.selected(), 0);
        // Tab applies the selected (row 0 = undo): swallowed, restores the Latin text, switches to Latin, hides bubble
        let o = tab(&mut e); assert!(o.swallow);
        assert_eq!(o.actions[0], Action::Replace { delete: 7, insert: "l;ylfu ".into(), then: None });
        assert!(o.actions.contains(&Action::HideBubble)); assert!(o.actions.contains(&Action::SwitchInput(InputLang::Latin)));
        assert!(!e.bubble_visible());
        // with the bubble gone, Tab is an ordinary key again
        let o = tab(&mut e); assert!(types_only_a_tab(&o), "{:?}", o.actions);
    }
    #[test] fn legacy_esc_dismisses_and_typing_hides() {
        let Some(mut e) = engine() else { return };
        e.opts.auto_convert = true; e.auto_safe = true;
        e.opts.live = false;
        typ(&mut e, "l;ylfu "); assert!(e.bubble_visible());
        assert!(e.is_bubble_key(&Key::Tab)); assert!(!e.is_bubble_key(&Key::Char('a')));
        let o = e.on_key(Key::Esc); assert!(o.swallow); assert_eq!(o.actions, vec![Action::HideBubble]);
        assert!(!e.on_key(Key::Esc).swallow); assert!(!e.is_bubble_key(&Key::Tab));
        typ(&mut e, "l;ylfu "); assert!(e.bubble_visible());
        let o = e.on_key(Key::Char('h')); assert!(!o.swallow); assert_eq!(o.actions, vec![Action::HideBubble]);
    }
    #[test] fn live_bubble_mid_word_and_tab_apply() {
        let Some(mut e) = engine() else { return };
        e.opts.live_show = 0.5; e.opts.live_stable = 2; e.opts.live_min_len = 3;
        // "l;ylfu" = สวัสดี: no bubble before 3 keys, then it needs 2 stable keystrokes
        let o = typ(&mut e, "l;"); assert!(o.iter().all(|x| x.actions.is_empty() && !x.swallow));
        let mut first = None;
        for (i, c) in "ylfu".chars().enumerate() { let o = e.on_key(Key::Char(c)); assert!(!o.swallow);
            if first.is_none() && bubble_items(&o).is_some() { first = Some(i + 3) } }
        let k = first.expect("live bubble shows mid-word"); assert!(k >= 4, "stability: not before keystroke 4, got {k}");
        assert!(e.live_visible());
        let o = tab(&mut e); assert!(o.swallow);
        assert_eq!(o.actions[0], Action::Replace { delete: 6, insert: "สวัสดี".into(), then: None });
        assert!(o.actions.contains(&Action::SwitchInput(InputLang::Thai))); assert!(!e.bubble_visible()); assert_eq!(e.buffer(), "");
    }
    /// `l;ylfu` with the live bubble up and arrow-key picking on.
    fn railed() -> Option<(Engine, usize)> {
        let mut e = engine()?;
        e.opts.live_show = 0.5; e.opts.live_stable = 1; e.opts.live_min_len = 3; e.opts.pick_arrows = true;
        typ(&mut e, "l;ylfu"); assert!(e.live_visible());
        let n = e.bubble.len(); Some((e, n))
    }
    #[test] fn plain_arrows_are_navigation_without_the_setting() {
        let Some((mut e, _)) = railed() else { return };
        e.opts.pick_arrows = false;
        assert!(!e.is_bubble_key(&Key::Arrow(Arrow::Up)));
        let o = e.on_key(Key::Arrow(Arrow::Up)); assert!(!o.swallow); assert_eq!(o.actions, vec![Action::HideBubble]); assert_eq!(e.buffer(), "");
    }
    #[test] fn left_right_before_up_move_the_caret() {
        let Some((mut e, _)) = railed() else { return };
        assert!(e.is_bubble_key(&Key::Arrow(Arrow::Up)));
        for a in [Arrow::Left, Arrow::Right, Arrow::Down] { assert!(!e.is_bubble_key(&Key::Arrow(a)), "{a:?}") }
        let o = e.on_key(Key::Arrow(Arrow::Right)); assert!(!o.swallow); assert!(!e.bubble_visible());
        assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Enter)), "never entered: Enter is an ordinary Enter");
    }
    #[test] fn up_enters_the_bubble_and_left_right_move() {
        let Some((mut e, n)) = railed() else { return };
        let o = e.on_key(Key::Arrow(Arrow::Up)); assert!(o.swallow); assert_eq!(o.actions, vec![Action::Focus(Rail::Arrows)]);
        assert!(e.is_bubble_key(&Key::Arrow(Arrow::Left))); assert!(e.is_bubble_key(&Key::Boundary(Boundary::Enter)));
        let o = e.on_key(Key::Arrow(Arrow::Right)); assert!(o.swallow); assert_eq!(o.actions, vec![Action::Select(1 % n)]);
        let o = e.on_key(Key::Arrow(Arrow::Left)); assert!(o.swallow); assert_eq!(o.actions, vec![Action::Select(0)]);
        // Down leaves; the bubble and the word stay
        let o = e.on_key(Key::Arrow(Arrow::Down)); assert!(o.swallow); assert_eq!(o.actions, vec![Action::Focus(Rail::Out)]);
        assert!(e.bubble_visible()); assert_eq!(e.buffer(), "l;ylfu");
        assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Enter)), "out again: Enter is an ordinary Enter");
    }
    #[test] fn up_again_applies() {
        let Some((mut e, _)) = railed() else { return };
        e.on_key(Key::Arrow(Arrow::Up));
        let o = e.on_key(Key::Arrow(Arrow::Up)); assert!(o.swallow);
        assert_eq!(o.actions[0], Action::Replace { delete: 6, insert: "สวัสดี".into(), then: None });
        assert!(!e.bubble_visible()); assert!(!e.is_bubble_key(&Key::Arrow(Arrow::Up)), "no bubble: Up moves the caret");
    }
    #[test] fn enter_in_the_bubble_applies() {
        let Some((mut e, _)) = railed() else { return };
        e.on_key(Key::Arrow(Arrow::Up));
        let o = e.on_key(Key::Boundary(Boundary::Enter)); assert!(o.swallow);
        assert_eq!(o.actions[0], Action::Replace { delete: 6, insert: "สวัสดี".into(), then: None });
        assert!(!e.bubble_visible()); assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Enter)));
        // not entered: Enter is an ordinary Enter
        let Some((mut e, _)) = railed() else { return };
        assert!(!e.on_key(Key::Boundary(Boundary::Enter)).swallow);
    }
    #[test] fn typing_leaves_the_bubble() {
        let Some((mut e, _)) = railed() else { return };
        e.on_key(Key::Arrow(Arrow::Up));
        let o = e.on_key(Key::Char('a')); assert!(!o.swallow); assert_eq!(o.actions.first(), Some(&Action::Focus(Rail::Out)));
        assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Enter)));
    }
    #[test] fn tab_still_applies_inside_the_bubble() {
        let Some((mut e, n)) = railed() else { return };
        if n < 2 { return }
        e.on_key(Key::Arrow(Arrow::Up)); e.on_key(Key::Arrow(Arrow::Right));
        let o = tab(&mut e); assert!(o.swallow); assert!(o.actions.iter().any(|a| matches!(a, Action::Replace { .. }))); assert!(!e.bubble_visible());
        assert!(!e.is_bubble_key(&Key::Arrow(Arrow::Left)), "no bubble: Left moves the caret");
    }
    #[test] fn suggestion_shows_before_space() {
        let Some(mut e) = engine() else { return };
        let mut first = None;
        for (i, c) in "l;ylfu".chars().enumerate() {
            let o = e.on_key(Key::Char(c));
            if first.is_none() && bubble_items(&o).is_some() { first = Some(i + 1); }
        }
        let k = first.expect("bubble before space");
        assert!(k < 6, "showed on key {k}; space would be the next key");
        assert!(e.live_visible());
        e.reset();
        let o = typ(&mut e, ";b");
        assert!(o.iter().all(|x| bubble_items(x).is_none()), "2 keys are too few for the live bubble");
        let o = e.on_key(Key::Boundary(Boundary::Space));
        assert!(bubble_items(&o).is_some(), "a 2-character word is offered after Space");
    }
    #[test] fn live_bubble_stays_off_for_english_and_hides_when_confidence_drops() {
        let Some(mut e) = engine() else { return };
        e.opts.live_show = 0.5;
        let o = typ(&mut e, "hello world function return ");
        assert!(o.iter().all(|x| bubble_items(x).map_or(true, |v| !matches!(v[0].kind, BubbleKind::Live { .. }))));
        e.reset(); e.opts.live_stable = 1; e.opts.live_show = 0.0; e.opts.live_min_len = 1;
        typ(&mut e, "l;y"); assert!(e.live_visible());
        e.opts.live_show = 1.1; let o = e.on_key(Key::Char('l')); assert!(o.actions.contains(&Action::HideBubble)); assert!(!e.bubble_visible());
    }
    /// Type a Thai string the way the platform reports it while Kedmanee is active: as the US keys that produced it.
    fn typ_th(e: &mut Engine, th: &str) -> Vec<Outcome> {
        e.set_thai_active(true);
        typ(e, &typethai_core::reverse::th_text_to_keys(th).expect("typeable on Kedmanee"))
    }
    fn replaced(o: &[Outcome]) -> Vec<String> { o.iter().flat_map(|x| x.actions.iter()).filter_map(|a| if let Action::Replace { insert, .. } = a { Some(insert.clone()) } else { None }).collect() }
    #[test] fn go_on_the_thai_layout_is_offered_after_space() {
        let Some(mut e) = engine() else { return };
        e.opts.complete = CompleteMode::Pause;
        for before in ["", "ไป ", "ทำ "] {
            e.reset(); typ_th(&mut e, before);
            let o = typ_th(&mut e, "เน");
            assert!(o.iter().all(|x| x.actions.iter().all(|a| !matches!(a, Action::Replace { .. }))));
            e.on_idle(Instant::now() + Duration::from_secs(5));
            assert!(e.bubble.iter().all(|b| b.label != "go"), "{before:?}: not while typing: {:?}", e.bubble);
            assert!(!e.on_key(Key::Boundary(Boundary::Space)).swallow);
            assert_eq!(e.bubble, [BubbleItem { label: "go".into(), kind: BubbleKind::ConvertPrev { k: 0 } }], "{before:?}: that word alone");
            let o = tab(&mut e);
            assert!(o.actions.contains(&Action::Replace { delete: 3, insert: "go ".into(), then: None }), "{before:?}: {o:?}");
            assert!(o.actions.contains(&Action::SwitchInput(InputLang::Latin)));
        }
    }
    #[test] fn only_space_offers_go() {
        // no model: the offer does not depend on one, and this runs in CI
        for (b, offered) in [(Boundary::Space, true), (Boundary::Tab, false), (Boundary::Enter, false)] {
            let mut e = bare_engine(&[], &[]);
            e.set_thai_active(true); typ(&mut e, "go");
            assert!(e.bubble.is_empty(), "nothing while typing: {:?}", e.bubble);
            e.on_key(Key::Boundary(b));
            assert_eq!(e.bubble.iter().any(|i| i.label == "go"), offered, "{b:?}: {:?}", e.bubble);
        }
        for th in ["เนื้อ", "เนี่ย", "เน็ต", "อยากเน"] {
            let mut e = bare_engine(&[], &[]);
            e.set_thai_active(true); typ(&mut e, &th_text_to_keys(th).unwrap());
            e.on_key(Key::Boundary(Boundary::Space));
            assert!(e.bubble.is_empty(), "{th}: {:?}", e.bubble);
        }
    }
    #[test] fn the_english_rule_without_a_model() {
        // a classifier that is sure every word is Thai: only the English rule keeps a word English
        let sure = |english: &[&str]| {
            let mut e = bare_engine(&["สวัสดี", "เพราะ", "ดี"], &[]);
            e.personal.base.stage2.b = 10.0;
            for n in [&mut e.det.thai, &mut e.det.english] { (n.vocab, n.lambdas) = (100.0, [0.0, 0.0, 0.0, 1.0]); } // finite scores
            e.english.add(&english.iter().map(|w| w.to_string()).collect::<Vec<_>>());
            e.opts.auto_convert = true; e.auto_safe = true; e.opts.auto_level = AutoLevel::Eager;
            e
        };
        let mut e = sure(&[]);
        e.opts.auto_convert = false;
        // at Space: while typing it is already held back as the start of gridlines
        typ(&mut e, "grid ");
        assert_eq!(layout_rows(&e), ["เพรก"], "offered without the list");
        for word in ["grid", "Grid", "grid,"] {
            let mut e = sure(&["grid", "fu"]);
            for c in word.chars() { e.on_key(Key::Char(c)); assert!(layout_rows(&e).is_empty(), "{word} at {c}: {:?}", e.bubble); }
            assert!(!e.auto_now(word) && !e.guess_anchor_ok(word, false), "{word}");
            let o = e.on_key(Key::Boundary(Boundary::Space));
            assert!(!o.swallow && layout_rows(&e).is_empty(), "{word} + Space: {o:?}");
        }
        for th in ["สวัสดี", "เพราะ", "ดี"] {
            let mut e = sure(&["grid", "fu"]);
            e.opts.auto_convert = false;
            typ(&mut e, &th_text_to_keys(th).unwrap());
            e.on_key(Key::Boundary(Boundary::Space));
            assert_eq!(layout_rows(&e), [th]);
        }
    }
    #[test] fn thai_words_that_start_like_go_are_left_alone() {
        let Some(mut e) = engine() else { return };
        e.opts.complete = CompleteMode::Pause;
        for th in ["เนื้อ", "เนี่ย", "เน็ต", "เนย", "เนอะ", "เนื่องจาก", "เน้น", "อยากเน"] {
            e.reset();
            for c in th_text_to_keys(th).unwrap().chars() {
                e.set_thai_active(true); e.on_key(Key::Char(c)); e.on_idle(Instant::now() + Duration::from_secs(5));
                assert!(e.bubble.iter().all(|b| b.label != "go"), "{th}: {:?}", e.bubble);
            }
            e.on_key(Key::Boundary(Boundary::Space));
            assert!(e.bubble.iter().all(|b| b.label != "go"), "{th} + Space: {:?}", e.bubble);
        }
    }
    /// The personal model at the most it can add to every word (`max_drift`): what a user who converts a lot ends with.
    fn drifted(e: &mut Engine) { e.personal.state.db = DEFAULT_PERSONAL.max_drift; }
    fn layout_rows(e: &Engine) -> Vec<String> {
        e.bubble.iter().filter(|b| matches!(b.kind, BubbleKind::Live { .. } | BubbleKind::Convert { .. } | BubbleKind::Guess { .. } | BubbleKind::UndoConversion)).map(|b| b.label.clone()).collect()
    }
    #[test] fn english_with_no_thai_reading_is_not_offered_as_thai() {
        let Some(mut e) = engine_typo() else { return };
        e.load_completers(&mut model().unwrap());
        e.opts.live = true; e.opts.auto_convert = true; e.auto_safe = true; e.opts.auto_level = AutoLevel::Eager;
        for drift in [false, true] {
            if drift { drifted(&mut e) }
            for before in ["", "use the ", "wx ", "wx dbo "] {
                for word in ["grid", "Grid", "GRID", "grid,", "grid.", "(grid)", "grids", "gridlines", "grip", "desk", "disk", "skip", "milk", "risk", "i'm", "csv", "zbrush", "grid;", "grid:", "grid-cols", "grid_size", "TikTok"] {
                    let case = format!("{before:?} {word} drift={drift}");
                    e.reset(); e.set_thai_active(false); typ(&mut e, before); e.set_thai_active(false);
                    for c in word.chars() {
                        e.on_key(Key::Char(c)); e.on_idle(Instant::now() + Duration::from_secs(5));
                        // part of a word may be Thai by itself (`ski` หาร of skip); a word is not
                    let part = e.word != word;
                    assert!(layout_rows(&e).iter().all(|l| part && e.det.th_dict.has(l)), "{case}, at {c}: {:?}", e.bubble);
                    }
                    e.on_key(Key::Hotkey(Hotkey::Guess));
                    assert!(layout_rows(&e).is_empty(), "{case}, guess: {:?}", e.bubble);
                    assert!(e.word_rows("", word, false, None).iter().all(|b| !matches!(b.kind, BubbleKind::Convert { .. })), "{case}, word rows");
                    assert!(!e.auto_now(word), "{case}, auto-convert");
                    let o = e.on_key(Key::Boundary(Boundary::Space));
                    assert!(!o.swallow && layout_rows(&e).is_empty(), "{case}, Space: {o:?}");
                    let o = tab(&mut e);
                    assert!(!o.actions.iter().any(|a| matches!(a, Action::Replace { insert, .. } if lang_of(insert) == InputLang::Thai)), "{case}, Tab: {o:?}");
                }
            }
            assert!(e.selection_flips("use grid", &word_spans("use grid")).iter().all(Option::is_none), "selection, drift={drift}");
        }
        // asked for by name, the conversion is still there
        e.reset(); e.set_thai_active(false); typ(&mut e, "grid");
        let o = e.on_key(Key::Hotkey(Hotkey::ForceConvert));
        assert!(o.actions.contains(&Action::Replace { delete: 4, insert: "เพรก".into(), then: None }), "{o:?}");
    }
    #[test] fn thai_typed_on_the_english_layout_is_still_offered() {
        let Some(mut e) = engine_typo() else { return };
        e.load_completers(&mut model().unwrap());
        e.opts.live = true;
        // words, slang, and keys that are English as well: `fu` ดี, `ok` นา, `div` กรอ, `gm` เท
        for th in ["สวัสดี", "ครับ", "ขอบคุณ", "เพราะ", "เพราะว่า", "นี่", "ไป", "ดี", "นา", "กรอ", "เท", "โอเค", "เน็ต", "จริงเหรอ", "แป๊บ", "ไม่เป็นไร", "สวัสดีครับ", "เมม", "แงง", "งอล", "ทำไม"] {
            e.reset(); e.set_thai_active(false);
            let keys = th_text_to_keys(th).unwrap();
            typ(&mut e, &keys);
            if ["สวัสดี", "เพราะ", "เพราะว่า", "ขอบคุณ"].contains(&th) { assert!(layout_rows(&e).iter().any(|l| l == th), "{th}, while typing: {:?}", e.bubble) }
            e.on_key(Key::Boundary(Boundary::Space));
            assert!(layout_rows(&e).iter().any(|l| l == th), "{th}: {:?}", e.bubble);
        }
    }
    #[test] fn a_word_taught_as_thai_is_still_offered() {
        let Some(mut e) = engine_typo() else { return };
        e.load_completers(&mut model().unwrap());
        for _ in 0..4 { e.reset(); e.set_thai_active(false); typ(&mut e, "grid"); e.on_key(Key::Hotkey(Hotkey::ForceConvert)); }
        e.reset(); e.set_thai_active(false); typ(&mut e, "grid ");
        assert_eq!(layout_rows(&e), ["เพรก"]);
    }
    #[test] fn auto_reverse_i_dont_know() {
        let Some(mut e) = engine() else { return };
        e.opts.auto_convert = true; e.auto_safe = true; e.opts.auto_level = AutoLevel::Balanced;
        e.opts.live = false;
        // exactly what the user typed: 'i dont know' on the Thai layout, then Enter. Each sure word flips on its own at
        // its boundary; `i` (one key) never does: no earlier words are flipped with no key pressed
        let mut o = typ_th(&mut e, "ร กนืะ าืนไ"); o.push(e.on_key(Key::Boundary(Boundary::Enter)));
        let r = replaced(&o);
        assert!(r.last().is_some_and(|w| w == "know") && !r.iter().any(|w| w.starts_with('i')), "{r:?}");
        assert!(o.iter().flat_map(|x| x.actions.iter()).any(|a| *a == Action::SwitchInput(InputLang::Latin)));
        let all: Vec<&Action> = o.iter().flat_map(|x| x.actions.iter()).collect();
        assert!(all.contains(&&Action::Replace { delete: 4, insert: "know".into(), then: Some(Boundary::Enter) }), "{all:?}");
    }
    #[test] fn auto_reverse_variants() {
        let Some(mut e) = engine() else { return };
        e.opts.auto_convert = true; e.auto_safe = true; e.opts.auto_level = AutoLevel::Balanced;
        e.opts.live = false;
        for th in ["กนืะ าืนไ", "ร กนืงะ าืนไ", "ณ กนืงะ าืนไ"] {
            e.reset();
            let mut o = typ_th(&mut e, th); o.push(e.on_key(Key::Boundary(Boundary::Enter)));
            let got = replaced(&o);
            eprintln!("{th} -> {got:?}");
            assert_eq!(got.last().map(String::as_str), Some("know"), "{th}");
        }
    }
    #[test] fn reverse_keeps_real_thai() {
        let Some(mut e) = engine() else { return };
        for th in ["สวัสดีครับ วันนี้อากาศดี", "ไม่รู้ ไม่ชี้", "555 ขำมาก", "กิน ข้าว ยัง", "โอเค ได้ เลย", "ครับ", "คะ", "นะ"] {
            e.reset();
            let Some(keys) = typethai_core::reverse::th_text_to_keys(th) else { continue };
            e.set_thai_active(true);
            let mut o = typ(&mut e, &keys); o.push(e.on_key(Key::Boundary(Boundary::Enter)));
            assert!(replaced(&o).is_empty(), "{th}: {:?}", replaced(&o));
            assert!(o.iter().all(|x| !x.swallow), "{th}");
        }
    }
    #[test] fn auto_reverse_undo_switches_back_to_thai() {
        let Some(mut e) = engine() else { return };
        e.opts.auto_convert = true; e.auto_safe = true; e.opts.auto_level = AutoLevel::Balanced;
        e.opts.live = false;
        typ_th(&mut e, "าืนไ ");
        // the OS is on ABC now; Tab (bubble key) applies the undo row
        e.set_thai_active(false); assert!(e.bubble_visible());
        let o = tab(&mut e); assert!(o.swallow);
        assert_eq!(o.actions[0], Action::Replace { delete: 5, insert: "าืนไ ".into(), then: None });
        assert!(o.actions.contains(&Action::SwitchInput(InputLang::Thai)));
        assert!(e.auto_undone.contains("know"), "an undo by its row is remembered too");
    }
    #[test] fn reverse_live_bubble_and_tab() {
        let Some(mut e) = engine() else { return };
        e.opts.rev_live = 0.5;
        let o = typ_th(&mut e, "าืนไ"); // "know"
        assert!(o.iter().any(|x| bubble_items(x).is_some_and(|v| matches!(v[0].kind, BubbleKind::Live { .. }))), "live bubble mid-word");
        let o = tab(&mut e); assert!(o.swallow);
        assert_eq!(o.actions[0], Action::Replace { delete: 4, insert: "know".into(), then: None });
        assert!(o.actions.contains(&Action::SwitchInput(InputLang::Latin)));
    }
    #[test] fn legacy_switch_input_can_be_disabled() {
        let Some(mut e) = engine() else { return };
        e.opts.auto_convert = true; e.auto_safe = true;
        e.opts.switch_input = false;
        let o = typ(&mut e, "l;ylfu "); assert!(!o.last().unwrap().actions.iter().any(|a| matches!(a, Action::SwitchInput(_))));
    }
    // ---------- "Auto-convert when sure" ----------
    fn auto_on(e: &mut Engine, level: AutoLevel) { e.opts.auto_convert = true; e.opts.auto_level = level; e.auto_safe = true; }
    fn converted(o: &[Outcome]) -> bool { o.iter().any(|x| x.swallow && x.actions.iter().any(|a| matches!(a, Action::Replace { .. }))) }
    #[test] fn auto_convert_is_off_by_default() {
        let Some(mut e) = engine() else { return };
        assert!(!Options::default().auto_convert && !e.auto_safe);
        e.auto_safe = true;
        let o = typ(&mut e, "l;ylfu "); assert!(!converted(&o), "{o:?}");
        assert!(e.bubble.iter().any(|b| matches!(b.kind, BubbleKind::Convert { .. })), "the bubble offers it");
    }
    #[test] fn auto_convert_converts_a_sure_word_at_space_and_switches_the_input() {
        let Some(mut e) = engine() else { return };
        auto_on(&mut e, AutoLevel::Cautious);
        let mut log = vec![]; feed(&mut e, &mut log, "l;ylfu ");
        assert_eq!(screen(&log), "สวัสดี ");
        assert!(log.last().unwrap().1.actions.contains(&Action::SwitchInput(InputLang::Thai)));
        assert!(matches!(e.bubble[0].kind, BubbleKind::UndoConversion), "the bubble shows what was typed, to take it back");
    }
    #[test] fn auto_convert_waits_for_a_confirmed_text_field_and_skips_excluded_apps() {
        let Some(mut e) = engine() else { return };
        auto_on(&mut e, AutoLevel::Eager);
        e.auto_safe = false;
        assert!(!converted(&typ(&mut e, "l;ylfu ")), "focus nobody could classify: the bubble only");
        e.reset(); e.auto_safe = true; e.auto_app_excluded = true;
        assert!(!converted(&typ(&mut e, "l;ylfu ")), "a terminal or code editor");
        e.reset(); e.auto_app_excluded = false; e.paused = true;
        assert!(!converted(&typ(&mut e, "l;ylfu ")), "paused");
        e.paused = false; e.reset(); e.never.insert("l;ylfu".into());
        assert!(!converted(&typ(&mut e, "l;ylfu ")), "don't translate");
        e.never.clear(); e.reset();
        assert!(converted(&typ(&mut e, "l;ylfu ")));
    }
    #[test] fn auto_convert_leaves_english_short_words_and_addresses_alone() {
        let Some(mut e) = engine() else { return };
        for level in AutoLevel::ALL {
            auto_on(&mut e, level);
            for line in ["hello world ", "I will send you the file tomorrow ", "www.google.com ", "user@example.com ", "docs.rs ", "lol omg ok ", "git commit -m "] {
                e.reset(); let o = typ(&mut e, line); assert!(!converted(&o), "{level:?} {line:?}: {:?}", replaced(&o));
            }
        }
        auto_on(&mut e, AutoLevel::Cautious);
        e.reset(); assert!(!converted(&typ(&mut e, "wo ")), "two keys: offered after Space, never converted on its own");
    }
    #[test] fn auto_convert_undo_restores_switches_back_and_is_not_repeated() {
        let Some(mut e) = engine() else { return };
        auto_on(&mut e, AutoLevel::Cautious);
        let mut log = vec![]; feed(&mut e, &mut log, "l;ylfu ");
        assert_eq!(screen(&log), "สวัสดี ");
        hot(&mut e, &mut log, Hotkey::Undo);
        assert_eq!(screen(&log), "l;ylfu ", "the text comes back");
        assert!(log.last().unwrap().1.actions.contains(&Action::SwitchInput(InputLang::Latin)), "and the input source");
        assert!(e.auto_undone.contains("l;ylfu") && e.prefs_dirty);
        assert_eq!(e.personal.state.events, 1.0, "the personal model learned the undo too");
        // typed again (on the English layout the undo switched back to): offered, not converted
        e.set_thai_active(false); e.prefs_dirty = false;
        let o = typ(&mut e, "l;ylfu "); assert!(!converted(&o));
        assert!(e.bubble.iter().any(|b| matches!(b.kind, BubbleKind::Convert { .. })));
        // a manual conversion undone is not remembered: only what typeThai did on its own
        let mut e2 = engine().unwrap(); auto_on(&mut e2, AutoLevel::Cautious); e2.opts.auto_convert = false;
        typ(&mut e2, "l;ylfu "); tab(&mut e2); e2.on_key(Key::Hotkey(Hotkey::Undo));
        assert!(e2.auto_undone.is_empty());
        // forgetting the word, or resetting learning, lets it convert again
        assert!(e.apply_settings(SettingsCmd::Forget("l;ylfu".into())) && e.auto_undone.is_empty());
        e.auto_undone.insert("l;ylfu".into()); e.apply_settings(SettingsCmd::ResetLearning); assert!(e.auto_undone.is_empty());
    }
    #[test] fn auto_convert_with_the_live_bubble_up_remembers_the_undo_of_space() {
        // the default Tab key: Space applies a live row; with auto on that is the automatic conversion
        let Some(mut e) = engine() else { return };
        e.opts.live = true; e.opts.tab_key = TabKey::SpaceApplies;
        auto_on(&mut e, AutoLevel::Cautious);
        let mut log = vec![]; feed(&mut e, &mut log, "l;ylfu ");
        assert_eq!(screen(&log), "สวัสดี ");
        hot(&mut e, &mut log, Hotkey::Undo);
        assert_eq!(screen(&log), "l;ylfu ");
        assert!(e.auto_undone.contains("l;ylfu"), "undoing the Space conversion is remembered");
        // next time the bubble still offers it, but Space is a plain space
        e.set_thai_active(false);
        let mut log = vec![]; feed(&mut e, &mut log, "l;ylfu");
        assert!(e.bubble.iter().any(|b| matches!(b.kind, BubbleKind::Live { .. })));
        feed(&mut e, &mut log, " "); assert_eq!(screen(&log), "l;ylfu ");
    }
    #[test] fn auto_convert_settings_round_trip() {
        let Some(mut e) = engine() else { return };
        assert!(e.apply_settings(SettingsCmd::SetAutoConvert(true)));
        assert!(e.apply_settings(SettingsCmd::SetAutoLevel(AutoLevel::Balanced)));
        let snap = e.settings_snapshot(); assert!(snap.auto_convert); assert_eq!(snap.auto_level, AutoLevel::Balanced);
        assert!(!e.apply_settings(SettingsCmd::SetAutoLevel(AutoLevel::Balanced)), "no change");
    }
    #[test] fn auto_convert_reverse_flips_a_sure_english_word() {
        let Some(mut e) = engine() else { return };
        auto_on(&mut e, AutoLevel::Balanced);
        // "dont know" typed on the Thai layout: `know` is a known English word, `dont` may or may not clear the bar
        let o = typ_th(&mut e, "กนืะ าืนไ ");
        let r = replaced(&o); assert!(r.contains(&"know".to_string()), "{r:?}");
        assert!(o.iter().flat_map(|x| x.actions.iter()).any(|a| *a == Action::SwitchInput(InputLang::Latin)));
        // real Thai stays
        for th in ["สวัสดีครับ วันนี้อากาศดี ", "ไม่รู้ ไม่ชี้ ", "ขำมาก ", "ครับ ", "นะ "] {
            e.reset(); let o = typ_th(&mut e, th); assert!(!converted(&o), "{th}: {:?}", replaced(&o));
        }
    }
    #[test] fn force_convert_current_word() {
        let Some(mut e) = engine() else { return };
        typ(&mut e, "hello ");
        let o = e.on_key(Key::Hotkey(Hotkey::ForceConvert));
        assert_eq!(o.actions[0], Action::Replace { delete: 6, insert: "้ำสสน ".into(), then: None });
        assert_eq!(e.personal.state.events, 1.0);
    }
    // ---------- default mode: nothing converts on a boundary; Tab / hotkeys apply the bubble ----------
    fn screen(o: &[(Option<char>, Outcome)]) -> String { screen_in(DeleteUnit::CodePoint, o) }
    /// The text an app that deletes `unit`s per Backspace ends up with.
    fn screen_in(unit: DeleteUnit, o: &[(Option<char>, Outcome)]) -> String {
        let mut sc = vec![]; for (t, x) in o { crate::platform::sim::apply(&mut sc, &x.actions, x.swallow, *t, unit); } sc.into_iter().collect()
    }
    fn key_of(c: char) -> Key { match c { ' ' => Key::Boundary(Boundary::Space), '\n' => Key::Boundary(Boundary::Enter), c => Key::Char(c) } }
    #[test] fn boundaries_never_convert_by_default() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false;
        let o = typ(&mut e, "l;ylfu ");
        assert!(o.iter().all(|x| !x.swallow && !x.actions.iter().any(|a| matches!(a, Action::Replace { .. }))), "space passes through");
        let items = bubble_items(o.last().unwrap()).expect("bubble offers the conversion");
        assert_eq!(items[0].label, "สวัสดี"); assert!(matches!(items[0].kind, BubbleKind::Convert { .. }));
        // Enter also passes through, and closes the bubble: what was offered is dismissed
        e.reset(); let o = typ(&mut e, "l;ylfu\n"); assert!(!o.last().unwrap().swallow); assert!(!e.bubble_visible());
        assert!(o.iter().all(|x| bubble_items(x).is_none()), "no bubble flashes up at Enter");
        // a bubble already up is hidden
        e.reset(); typ(&mut e, "l;ylfu "); assert!(e.bubble_visible());
        let o = e.on_key(Key::Boundary(Boundary::Enter)); assert!(!o.swallow); assert!(o.actions.contains(&Action::HideBubble)); assert!(!e.bubble_visible());
        // reverse mode too
        e.reset(); let mut o = typ_th(&mut e, "กนืะ าืนไ"); o.push(e.on_key(Key::Boundary(Boundary::Enter))); assert!(replaced(&o).is_empty()); assert!(!e.bubble_visible()); assert!(o.iter().all(|x| !x.swallow));
    }
    /// `engine()` left on the shipped Tab key (`TabKey::SpaceApplies`) and live rows, as a fresh install runs.
    fn engine_default() -> Option<Engine> { let mut e = engine()?; e.opts.tab_key = Options::default().tab_key; Some(e) }
    /// No key of these outcomes changed the text: nothing swallowed, nothing replaced.
    fn untouched(o: &[Outcome]) -> bool { o.iter().all(|x| !x.swallow && !x.actions.iter().any(|a| matches!(a, Action::Replace { .. }))) }
    #[test] fn space_never_converts_on_the_shipped_tab_key() {
        let Some(mut e) = engine_default() else { return };
        assert_eq!(e.opts.tab_key, TabKey::SpaceApplies); assert!(!e.opts.auto_convert); assert!(e.opts.live);
        // `dvd` is English and reads as กอก, a Thai word: Space types a space, not the conversion
        let mut log = vec![];
        feed(&mut e, &mut log, "hello dvd");
        assert_eq!(labels(&e), ["กอก"], "the live row is up"); assert!(matches!(e.bubble[0].kind, BubbleKind::Live { .. }));
        assert!(!e.space_hint, "the keycap says Tab, not Space");
        feed(&mut e, &mut log, " ");
        assert_eq!(screen(&log), "hello dvd ");
        // `git` reads as เระ, which is no Thai word: no row at all
        e.reset(); let mut log = vec![];
        feed(&mut e, &mut log, "hello git");
        assert!(labels(&e).is_empty(), "{:?}", labels(&e));
        e.reset();
        // mid-sentence English
        e.reset(); let mut log = vec![];
        feed(&mut e, &mut log, "so i pushed the git repo to main and it is fine ");
        assert_eq!(screen(&log), "so i pushed the git repo to main and it is fine ");
        // a wrong-layout word with its live row up: Space passes, and the bubble re-opens the finished word
        e.reset(); let mut log = vec![];
        feed(&mut e, &mut log, "l;ylfu");
        assert_eq!(labels(&e), ["สวัสดี"]);
        assert!(matches!(e.bubble[0].kind, BubbleKind::Live { .. }));
        assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)), "Space is not pulled into the engine for a live row");
        feed(&mut e, &mut log, " ");
        assert!(plain_space(&log.last().unwrap().1), "{:?}", log.last());
        assert_eq!(screen(&log), "l;ylfu ");
        assert_eq!(e.bubble[0].kind, BubbleKind::Convert { typed: "l;ylfu".into(), thai: "สวัสดี".into() }, "offered after Space");
        // ... and a Tab tap then Space applies it, keeping the one space
        feed(&mut e, &mut log, "\t ");
        assert_eq!(screen(&log), "สวัสดี ");
        e.set_thai_active(false);
        // Enter and punctuation pass through too
        e.reset(); assert!(untouched(&typ(&mut e, "l;ylfu\n")));
        e.reset(); assert!(untouched(&typ(&mut e, "hello git, ok! l;ylfu? ")));
        // English typed on the Thai layout: its reverse live row is not applied by Space or Enter
        e.reset(); e.opts.rev_live = 0.5;
        typ_th(&mut e, "าืนไ"); assert_eq!(labels(&e), ["know"]);
        assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)));
        assert!(untouched(&[e.on_key(Key::Boundary(Boundary::Space))]));
        e.reset(); typ_th(&mut e, "าืนไ"); assert!(untouched(&[e.on_key(Key::Boundary(Boundary::Enter))]));
        e.set_thai_active(false);
    }
    #[test] fn space_never_applies_a_wrong_layout_completion() {
        let Some(mut e) = engine_default() else { return };
        completers(&mut e, CompleteMode::Typing);
        // the keys of ภาษ on the English layout: live row, then completions that convert as they finish
        typ(&mut e, &keys("ภาษ")); assert_eq!(labels(&e), ["ภาษ", "ภาษา", "ภาษี"]);
        assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)));
        for b in e.bubble.clone() { assert!(e.converts(&b), "{b:?}") }
        // the first Tab tap lands on option 1 (Space would not have applied it), Esc leaves
        assert_eq!(tab(&mut e).actions, vec![Action::Focus(Rail::Tab)]); assert_eq!(e.selected(), 0);
        e.on_key(Key::Arrow(Arrow::Down)); assert_eq!(e.selected(), 0);
        e.on_key(Key::SelectNext);
        assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)), "a converting completion is highlighted");
        assert!(plain_space(&e.on_key(Key::Boundary(Boundary::Space))));
        // a completion in the script on screen still finishes the word on Space
        e.reset(); typ(&mut e, "hel"); assert_eq!(labels(&e), ["help", "hello", "helmet"]);
        assert!(!e.converts(&e.bubble[0].clone()));
        assert_eq!(first_replace(&e.on_key(Key::Boundary(Boundary::Space))), Some(&Action::Replace { delete: 0, insert: "p".into(), then: Some(Boundary::Space) }));
        // typo rows: a fix in the script on screen is applied by Space, one in the other script is not
        e.reset(); typ(&mut e, "ths");
        let fix = BubbleItem { label: "this".into(), kind: BubbleKind::Typo { word: "this".into() } };
        let conv = BubbleItem { label: "ทำ".into(), kind: BubbleKind::Typo { word: "ทำ".into() } };
        assert!(!e.converts(&fix)); assert!(e.converts(&conv));
        e.show(vec![conv], &mut vec![]); assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)));
        e.show(vec![fix], &mut vec![]); assert!(e.is_bubble_key(&Key::Boundary(Boundary::Space)));
    }
    #[test] fn accept_with_tab_or_space_is_still_an_opt_in_for_live_rows() {
        let Some(mut e) = engine_default() else { return };
        space_accepts(&mut e);
        typ(&mut e, "l;ylfu");
        assert_eq!(e.on_key(Key::Boundary(Boundary::Space)), applied(6, "สวัสดี", Some(Boundary::Space), InputLang::Thai));
        e.set_thai_active(false);
    }
    #[test] fn tab_and_ctrl_alt_digits_still_convert_on_the_shipped_tab_key() {
        let Some(mut e) = engine_default() else { return };
        // a Tab tap highlights the live row (it is not skipped: Space did not apply it), then Space applies it
        typ(&mut e, "l;ylfu"); assert_eq!(labels(&e), ["สวัสดี"]);
        let o = tab(&mut e); assert!(o.swallow); assert!(first_replace(&o).is_none(), "{o:?}");
        assert_eq!(e.selected(), 0);
        assert_eq!(first_replace(&e.on_key(Key::Boundary(Boundary::Space))), Some(&Action::Replace { delete: 6, insert: "สวัสดี".into(), then: Some(Boundary::Space) }));
        // Tab rolled into Space does the same
        e.reset(); e.set_thai_active(false); typ(&mut e, "l;ylfu"); e.on_key(Key::Tab);
        assert_eq!(first_replace(&e.on_key(Key::Boundary(Boundary::Space))), Some(&Action::Replace { delete: 6, insert: "สวัสดี".into(), then: Some(Boundary::Space) }));
        e.on_key(Key::TabUp);
        // ⌃⌥1 applies the live row; ⌃⌥2 / ⌃⌥3 the rows after it
        e.reset(); e.set_thai_active(false); typ(&mut e, "l;ylfu");
        assert_eq!(e.on_key(Key::Hotkey(Hotkey::Accept(0))), applied(6, "สวัสดี", None, InputLang::Thai));
        completers(&mut e, CompleteMode::Typing);
        e.reset(); e.set_thai_active(false); typ(&mut e, &keys("ภาษ"));
        assert_eq!(first_replace(&e.on_key(Key::Hotkey(Hotkey::Accept(1)))), Some(&Action::Replace { delete: 3, insert: "ภาษา".into(), then: None }));
        e.reset(); e.set_thai_active(false); typ(&mut e, &keys("ภาษ"));
        assert_eq!(first_replace(&e.on_key(Key::Hotkey(Hotkey::Accept(2)))), Some(&Action::Replace { delete: 3, insert: "ภาษี".into(), then: None }));
    }
    #[test] fn tab_after_space_converts_previous_word() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false;
        let mut log: Vec<(Option<char>, Outcome)> = "l;ylfu  ".chars().map(|c| (Some(c), e.on_key(key_of(c)))).collect(); // two spaces
        assert!(e.bubble_visible(), "extra space keeps the bubble");
        log.push((Some('\t'), tab(&mut e)));
        assert!(log.last().unwrap().1.swallow);
        assert_eq!(screen(&log), "สวัสดี  ");
        assert!(log.last().unwrap().1.actions.contains(&Action::SwitchInput(InputLang::Thai)));
        // ^Z undoes it
        let o = e.on_key(Key::Hotkey(Hotkey::Undo)); log.push((None, o)); assert_eq!(screen(&log), "l;ylfu  ");
    }
    #[test] fn next_word_or_caret_move_hides_bubble() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false;
        typ(&mut e, "l;ylfu "); assert!(e.bubble_visible());
        let o = e.on_key(Key::Char('h')); assert_eq!(o.actions, vec![Action::HideBubble]); assert!(!e.bubble_visible());
        typ(&mut e, "ello l;ylfu "); assert!(e.bubble_visible());
        e.on_key(Key::Nav); assert!(!e.bubble_visible());
        // Tab with no bubble is a plain Tab
        typ(&mut e, "hello"); let o = tab(&mut e); assert!(types_only_a_tab(&o), "{:?}", o.actions);
    }
    #[test] fn hotkey_applies_after_boundary() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false;
        typ(&mut e, "l;ylfu ");
        let o = e.on_key(Key::Hotkey(Hotkey::Accept(0))); assert!(o.swallow);
        assert_eq!(o.actions[0], Action::Replace { delete: 7, insert: "สวัสดี ".into(), then: None });
    }
    #[test] fn reverse_i_dont_know_with_tab() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false;
        // 'i dont know' typed on the Thai layout, then Space (passes through); the bubble offers the whole phrase
        let keys = typethai_core::reverse::th_text_to_keys("ร กนืะ าืนไ").unwrap();
        e.set_thai_active(true);
        let mut log: Vec<(Option<char>, Outcome)> = vec![];
        for c in keys.chars() { let shown = if c == ' ' { ' ' } else { en_to_th(&c.to_string()).chars().next().unwrap() }; log.push((Some(shown), e.on_key(key_of(c)))); }
        log.push((Some(' '), e.on_key(Key::Boundary(Boundary::Space))));
        assert_eq!(screen(&log), "ร กนืะ าืนไ ", "nothing replaced automatically");
        let items = e.bubble.clone(); assert_eq!(items.len(), 1); assert_eq!(items[0].label, "i dont know");
        log.push((Some('\t'), tab(&mut e)));
        assert_eq!(screen(&log), "i dont know ");
        assert!(log.last().unwrap().1.actions.contains(&Action::SwitchInput(InputLang::Latin)));
        // undo restores all three words
        log.push((None, e.on_key(Key::Hotkey(Hotkey::Undo)))); assert_eq!(screen(&log), "ร กนืะ าืนไ ");
    }
    #[test] fn reverse_real_thai_gets_no_bubble() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false;
        for th in ["สวัสดีครับ วันนี้อากาศดี", "ไม่รู้ ไม่ชี้", "กิน ข้าว ยัง", "ครับ"] {
            e.reset(); let mut o = typ_th(&mut e, th); o.push(e.on_key(Key::Boundary(Boundary::Enter)));
            assert!(o.iter().all(|x| bubble_items(x).is_none()), "{th}");
        }
    }
    #[test] fn na_offers_ok_on_the_thai_layout() {
        let Some(mut e) = engine() else { return };
        for never in [false, true] {
            e.reset(); e.never.clear(); if never { e.never.insert("ok".into()); }
            let o = typ_th(&mut e, "นา ");
            let items = o.iter().find_map(bubble_items).unwrap_or_else(|| panic!("นา offers ok (never: {never})"));
            assert_eq!(items[0].label, "ok");
            let applied = [e.on_key(Key::Tab), e.on_key(Key::TabUp)];
            assert_eq!(replaced(&applied), ["ok "], "Tab applies ok (never: {never})");
        }
        e.reset(); e.never.clear();
        assert!(typ_th(&mut e, "ทำนา ").iter().all(|x| bubble_items(x).is_none()), "นา inside a Thai word stays");
        // Tab right after the keys, before Space, offers it too
        e.reset(); typ_th(&mut e, "นา"); e.on_key(Key::Tab); e.on_key(Key::TabUp);
        assert_eq!(label0(&e).as_deref(), Some("ok"));
    }
    // ---------- Backspace / word delete / line delete keep (or close) the bubble ----------
    fn run(e: &mut Engine, log: &mut Vec<(Option<char>, Outcome)>, keys: &[Key]) {
        for k in keys { let t = match k { Key::Char(c) => Some(*c), Key::Boundary(b) => b.text().chars().next(), Key::Backspace => Some('\u{8}'), Key::WordDelete => Some('\u{17}'), Key::LineDelete => Some('\u{15}'), _ => None };
            let o = e.on_key(k.clone()); log.push((t, o)); }
    }
    fn label0(e: &Engine) -> Option<String> { e.bubble.first().map(|b| b.label.clone()) }
    #[test] fn backspace_mid_word_keeps_live_bubble() {
        let Some(mut e) = engine() else { return };
        e.opts.live_show = 0.5;
        typ(&mut e, "l;ylfu"); assert!(e.live_visible());
        let o = e.on_key(Key::Backspace);
        assert!(!o.swallow); assert!(!o.actions.contains(&Action::HideBubble), "no close/flicker: {:?}", o.actions);
        assert!(e.live_visible()); assert_eq!(e.buffer(), "l;ylf"); assert_eq!(label0(&e).unwrap(), en_to_th("l;ylf"));
        // below min length / empty: closes
        e.on_key(Key::Backspace); e.on_key(Key::Backspace); let o = e.on_key(Key::Backspace);
        assert_eq!(e.buffer(), "l;"); assert!(o.actions.contains(&Action::HideBubble)); assert!(!e.bubble_visible());
        // confidence drop closes too
        e.reset(); typ(&mut e, "l;ylfu"); e.opts.live_show = 1.1; let o = e.on_key(Key::Backspace); assert!(o.actions.contains(&Action::HideBubble));
    }
    #[test] fn backspace_after_space_reenters_word() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false;
        let mut log = vec![];
        run(&mut e, &mut log, &[Key::Char('l'), Key::Char(';'), Key::Char('y'), Key::Char('l'), Key::Char('f'), Key::Char('u'), Key::Boundary(Boundary::Space), Key::Boundary(Boundary::Space)]);
        assert!(e.bubble_visible());
        run(&mut e, &mut log, &[Key::Backspace]); assert!(e.bubble_visible()); assert_eq!(e.buffer(), ""); // extra space
        run(&mut e, &mut log, &[Key::Backspace]); assert!(e.bubble_visible(), "back inside the word"); assert_eq!(e.buffer(), "l;ylfu");
        assert_eq!(screen(&log), "l;ylfu");
        run(&mut e, &mut log, &[Key::Backspace]); assert_eq!(e.buffer(), "l;ylf"); assert!(e.bubble_visible());
        // Tab converts what's there now
        log.push((Some('\t'), tab(&mut e))); assert_eq!(screen(&log), en_to_th("l;ylf"));
        // delete a whole word with Backspace: closes when empty
        e.reset(); let mut log = vec![]; run(&mut e, &mut log, &"l;ylfu ".chars().map(key_of).collect::<Vec<_>>());
        run(&mut e, &mut log, &[Key::Backspace]); assert!(e.bubble_visible()); assert_eq!(e.buffer(), "l;ylfu");
        // shorter prefixes: shown while confident, closed once below the threshold / min length (and stays closed)
        let mut closed = false;
        for _ in 0..5 { run(&mut e, &mut log, &[Key::Backspace]); if !e.bubble_visible() { closed = true } else { assert!(!closed, "no re-open flicker") } }
        assert!(closed); assert_eq!(screen(&log), "l");
        let o = e.on_key(Key::Backspace); assert!(!e.bubble_visible(), "{:?}", o.actions); assert_eq!(e.buffer(), "");
    }
    #[test] fn reverse_live_offers_the_phrase() {
        let Some(mut e) = engine() else { return };
        e.set_thai_active(true);
        let mut label = None;
        for c in "i need".chars() {
            let o = e.on_key(if c == ' ' { Key::Boundary(Boundary::Space) } else { Key::Char(c) });
            if let Some(items) = bubble_items(&o) { label = Some(items[0].label.clone()); }
        }
        assert_eq!(label.as_deref(), Some("i need"), "the word before a confident word stays in the live bubble");
        let o = tab(&mut e);
        assert_eq!(o.actions[0], Action::Replace { delete: 6, insert: "i need".into(), then: None });
        e.reset();
        for c in "i need".chars() { e.on_key(if c == ' ' { Key::Boundary(Boundary::Space) } else { Key::Char(c) }); }
        e.on_key(Key::Backspace);
        assert_eq!(label0(&e).as_deref(), Some("i nee"));
        // a real Thai word is not pulled into the English phrase (it may keep the bubble off entirely)
        e.reset();
        typ_th(&mut e, "สวัสดี ");
        typ(&mut e, "need");
        assert!(label0(&e).is_none_or(|l| l == "need"), "{:?}", label0(&e));
    }
    #[test] fn reverse_phrase_backspace_keeps_remaining_words() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false;
        typ_th(&mut e, "ร กนืะ าืนไ "); assert_eq!(label0(&e).unwrap(), "i dont know");
        e.on_key(Key::Backspace); assert_eq!(e.buffer(), "know"); assert_eq!(label0(&e).unwrap(), "i dont know");
        e.on_key(Key::Backspace); assert_eq!(label0(&e).unwrap(), "i dont kno");
        for _ in 0..3 { e.on_key(Key::Backspace); }
        assert_eq!(e.buffer(), ""); assert_eq!(label0(&e).unwrap(), "i dont", "remaining words still offered");
        // Tab flips the remaining two words
        let o = tab(&mut e); assert_eq!(o.actions[0], Action::Replace { delete: 7, insert: "i dont ".into(), then: None });
        // phrase edited down to nothing closes
        e.reset(); typ_th(&mut e, "ร กนืะ "); assert_eq!(label0(&e).unwrap(), "i dont");
        for _ in 0..7 { e.on_key(Key::Backspace); }
        assert!(!e.bubble_visible()); assert_eq!(e.buffer(), "");
    }
    #[test] fn word_and_line_delete() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false;
        // reverse phrase: Option+Backspace removes "know " -> "i dont" still offered, again -> "i", again -> closed
        typ_th(&mut e, "ร กนืะ าืนไ ");
        e.on_key(Key::WordDelete); assert_eq!(label0(&e).unwrap(), "i dont");
        e.on_key(Key::WordDelete); assert!(e.bubble_visible()); assert_eq!(label0(&e).unwrap(), "i");
        let o = e.on_key(Key::WordDelete); assert!(o.actions.contains(&Action::HideBubble)); assert!(!e.bubble_visible());
        // forward: word delete of the only offered word closes
        e.reset(); e.set_thai_active(false); typ(&mut e, "l;ylfu "); assert!(e.bubble_visible());
        e.on_key(Key::WordDelete); assert!(!e.bubble_visible());
        // mid-word word delete clears the buffer
        e.reset(); typ(&mut e, "hello l;yl"); e.on_key(Key::WordDelete); assert_eq!(e.buffer(), "");
        // Cmd+Backspace: everything gone, closed
        typ(&mut e, "l;ylfu "); assert!(e.bubble_visible());
        let o = e.on_key(Key::LineDelete); assert!(!o.swallow); assert!(!e.bubble_visible()); assert_eq!(e.buffer(), "");
        // untracked text (Backspace with an empty history) resets
        e.reset(); let o = e.on_key(Key::Backspace); assert!(!o.swallow); assert!(!e.bubble_visible());
    }
    fn word_offered(e: &mut Engine, thai: bool) -> bool {
        e.reset();
        e.set_thai_active(thai);
        let mut shown = false;
        for c in [Key::Char('o'), Key::Char('k'), Key::Boundary(Boundary::Space)] {
            let o = e.on_key(c);
            shown |= e.bubble_visible() || bubble_items(&o).is_some();
        }
        shown
    }
    #[test]
    fn blocked_ok_is_not_offered_as_na() {
        let Some(mut e) = engine() else { return };
        assert!(word_offered(&mut e, false), "ok is offered as นา before it is blocked");
        e.never.insert("ok".into());
        assert!(!word_offered(&mut e, false), "forward ok stays as typed");
        e.reset();
        e.set_thai_active(false);
        typ(&mut e, "l;ylfu");
        assert!(e.bubble_visible(), "other words still suggest");
        // a blocked earlier word is left out of a reverse phrase
        e.never.clear();
        e.never.insert("i".into());
        e.set_thai_active(true);
        let mut label = None;
        for c in "i need".chars() {
            let o = e.on_key(if c == ' ' { Key::Boundary(Boundary::Space) } else { Key::Char(c) });
            if let Some(items) = bubble_items(&o) { label = Some(items[0].label.clone()); }
        }
        assert_ne!(label.as_deref(), Some("i need"));
    }
    #[test]
    fn settings_forget_and_reset_keep_the_never_list() {
        let Some(mut e) = engine() else { return };
        assert!(e.apply_settings(SettingsCmd::AddNever("นา".into())));
        assert!(e.blocked("OK"));
        assert!(!e.apply_settings(SettingsCmd::AddNever("two words".into())));
        assert!(!e.apply_settings(SettingsCmd::AddNever("นา".into())), "duplicate is not a change");
        e.personal.state.mem.insert("hi".into(), typethai_core::personal::Mem { kept: 2.0, conv: 1.0, t: 4.0 });
        assert_eq!(e.settings_snapshot().learned[0].word, "hi");
        assert_eq!(e.settings_snapshot().never, vec!["ok".to_string()]);
        assert!(e.apply_settings(SettingsCmd::Forget("HI".into())));
        assert!(e.settings_snapshot().learned.is_empty());
        e.personal.state.mem.insert("hi".into(), typethai_core::personal::Mem { kept: 1.0, conv: 0.0, t: 1.0 });
        assert!(e.apply_settings(SettingsCmd::ResetLearning));
        assert!(e.settings_snapshot().learned.is_empty());
        assert!(e.blocked("ok"), "reset clears learning and keeps the don't-translate list");
        assert!(e.apply_settings(SettingsCmd::SetCompletion(CompleteMode::Typing)));
        assert!(!e.apply_settings(SettingsCmd::SetCompletion(CompleteMode::Typing)), "same mode is not a change");
        assert_eq!(e.settings_snapshot().completion, CompleteMode::Typing);
        e.reset();
        e.set_thai_active(false);
        e.never.clear();
        typ(&mut e, "l;ylfu");
        assert!(e.bubble_visible());
        e.never.insert("l;ylfu".into());
        let hide = e.hide_if_blocked();
        assert!(hide.iter().any(|a| matches!(a, Action::HideBubble)));
        assert!(!e.bubble_visible());
    }
    fn feed(e: &mut Engine, log: &mut Vec<(Option<char>, Outcome)>, text: &str) {
        for c in text.chars() { log.push((Some(c), if c == '\t' { tab(e) } else { e.on_key(key_of(c)) })); }
    }
    fn hot(e: &mut Engine, log: &mut Vec<(Option<char>, Outcome)>, h: Hotkey) { log.push((None, e.on_key(Key::Hotkey(h)))); }
    #[test] fn guess_typo_correction_undoes_cleanly() {
        let Some(mut e) = engine_typo() else { return };
        let mut log = vec![];
        feed(&mut e, &mut log, "riht");
        hot(&mut e, &mut log, Hotkey::Guess);
        let label = label0(&e).expect("guess offered");
        assert_ne!(label, en_to_th("riht"), "the top typo correction is proposed");
        feed(&mut e, &mut log, "\t");
        assert_eq!(screen(&log), label);
        assert_eq!(e.buffer(), "");
        feed(&mut e, &mut log, " ");
        hot(&mut e, &mut log, Hotkey::Undo);
        assert_eq!(screen(&log), "riht ", "undo deletes the corrected word, not its raw Thai reading");
        // undo straight after a mid-word guess gives the buffer back
        e.reset(); log.clear();
        feed(&mut e, &mut log, "riht");
        hot(&mut e, &mut log, Hotkey::Guess);
        feed(&mut e, &mut log, "\t");
        hot(&mut e, &mut log, Hotkey::Undo);
        assert_eq!(screen(&log), "riht");
        assert_eq!(e.buffer(), "riht");
    }
    #[test] fn guess_phrase_with_buffer_undoes_as_one() {
        let Some(mut e) = engine_typo() else { return };
        let mut log = vec![];
        feed(&mut e, &mut log, "w,j l;ylfu");
        hot(&mut e, &mut log, Hotkey::Guess);
        assert_eq!(label0(&e).as_deref(), Some("ไม่ สวัสดี"));
        feed(&mut e, &mut log, "\t");
        assert_eq!(screen(&log), "ไม่ สวัสดี");
        hot(&mut e, &mut log, Hotkey::Undo);
        assert_eq!(screen(&log), "w,j l;ylfu");
        assert_eq!(e.buffer(), "l;ylfu");
    }
    #[test] fn double_tab_guesses_the_last_word() {
        let Some(mut e) = engine_typo() else { return };
        e.opts.suggest_band = 1.1; // no bubble at the first Tab
        let mut log = vec![];
        feed(&mut e, &mut log, "l;ylfu\t");
        assert!(!e.bubble_visible());
        feed(&mut e, &mut log, "\t");
        assert_eq!(label0(&e).as_deref(), Some("สวัสดี"));
        assert_eq!(screen(&log), "l;ylfu\t", "the second Tab only shows the proposal");
        feed(&mut e, &mut log, "\t");
        assert_eq!(screen(&log), "สวัสดี\t");
        hot(&mut e, &mut log, Hotkey::Undo);
        assert_eq!(screen(&log), "l;ylfu\t");
    }
    #[test] fn guess_skips_english_and_goes_stale() {
        let Some(mut e) = engine_typo() else { return };
        typ(&mut e, "hello");
        e.on_key(Key::Hotkey(Hotkey::Guess));
        assert!(!e.bubble_visible(), "plain English proposes nothing");
        e.reset();
        typ(&mut e, "riht");
        e.on_key(Key::Hotkey(Hotkey::Guess));
        assert!(e.bubble_visible());
        e.on_key(Key::Char('x'));
        assert!(!e.bubble_visible(), "a typed key makes the proposal stale");
        let o = tab(&mut e);
        assert!(types_only_a_tab(&o), "{:?}", o.actions);
    }
    #[test] fn guess_after_live_accept_measures_from_the_converted_word() {
        let Some(mut e) = engine_typo() else { return };
        e.opts.live = true;
        let mut log = vec![];
        feed(&mut e, &mut log, "w,j l;ylfu");
        assert!(e.live_visible());
        feed(&mut e, &mut log, "\t");
        assert_eq!(screen(&log), "w,j สวัสดี");
        // the next Tab is a plain tab; the one after it must not touch "w,j " through the converted word
        feed(&mut e, &mut log, "\t\t");
        assert_eq!(screen(&log), "w,j สวัสดี\t\t", "nothing left to guess: both Tabs are typed");
        log.clear(); e.reset();
        feed(&mut e, &mut log, "l;ylfu");
        feed(&mut e, &mut log, "\t");
        hot(&mut e, &mut log, Hotkey::Undo);
        assert_eq!(screen(&log), "l;ylfu", "a live conversion undoes back to the typed keys");
    }
    /// A speller that knows a few misspellings.
    struct FakeSpeller;
    impl Speller for FakeSpeller {
        fn guesses(&self, _: &str, word: &str) -> Option<Vec<String>> {
            let g: &[&str] = match word { "ths" => &["this", "the"], "thsi" => &["this"], "mu" => &["my"], _ => return None };
            Some(g.iter().map(|s| s.to_string()).collect())
        }
    }
    fn labels(e: &Engine) -> Vec<String> { e.bubble.iter().map(|b| b.label.clone()).collect() }
    #[test] fn english_typo_is_offered_and_undone() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false; e.speller = Some(Box::new(FakeSpeller));
        let mut log = vec![];
        feed(&mut e, &mut log, "is ths ");
        assert_eq!(labels(&e), ["this", "the"]);
        feed(&mut e, &mut log, "\t");
        assert_eq!(screen(&log), "is this ");
        hot(&mut e, &mut log, Hotkey::Undo);
        assert_eq!(screen(&log), "is ths ");
        // punctuation around the word stays
        e.reset();
        typ(&mut e, "thsi. ");
        assert_eq!(labels(&e), ["this."]);
        // spelled right: nothing
        e.reset();
        typ(&mut e, "hello ");
        assert!(!e.bubble_visible());
        e.opts.typo_suggestions = false;
        e.reset();
        typ(&mut e, "ths ");
        assert!(!e.bubble_visible(), "typo suggestions off");
    }
    #[test] fn english_spelling_sits_under_the_thai_reading() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false; e.speller = Some(Box::new(FakeSpeller));
        typ(&mut e, "mu ");
        assert_eq!(labels(&e), ["ที", "my"]);
    }
    use crate::rewrite::{Captured, Failure, Job, Preset, Reply, ReqId, Run};
    /// The worker's answer to a capture, with an API key stored.
    fn captured(id: ReqId, sel: Captured) -> Reply { Reply::Captured { id, sel, has_key: true, local: true } }
    /// Ctrl+Opt+R: swallowed, hands out a capture job.
    fn start(e: &mut Engine) -> ReqId {
        let o = e.on_key(Key::Hotkey(Hotkey::Rewrite)); assert!(o.swallow);
        match o.actions.last() { Some(Action::Rewrite(Job::Capture(id, _))) => *id, a => panic!("expected a capture job, got {a:?}") }
    }
    fn job_run(o: &Outcome) -> Run { match o.actions.last() { Some(Action::Rewrite(Job::Run(r))) => r.clone(), a => panic!("expected a run job, got {a:?}") } }
    /// Start, capture `text` and pick the first preset (after the local rows: the layout swap is always one).
    fn pending(e: &mut Engine, text: &str) -> Run {
        let id = start(e); e.on_reply(captured(id, Captured::Text(text.into())));
        let o = pick_preset(e, Preset::Fix); assert!(o.swallow); job_run(&o)
    }
    /// Highlight preset `p` (Shift+Down past the local rows), then apply it with Tab.
    fn pick_preset(e: &mut Engine, p: Preset) -> Outcome {
        let i = e.bubble.iter().position(|b| matches!(b.kind, BubbleKind::Rewrite(RewriteRow::Preset(q, _)) if q == p)).expect("the preset is offered");
        while e.selected() != i { e.on_key(Key::SelectNext); }
        tab(e)
    }
    /// The swap row's label for `text`.
    fn swapped(text: &str) -> String { swap_layout(text).expect("something to swap") }
    #[test] fn rewrite_fix_then_paste() {
        let Some(mut e) = engine() else { return };
        let id = start(&mut e);
        e.on_reply(captured(id, Captured::Text("helo wrld".into())));
        assert_eq!(presets(&e), Preset::ALL);
        let o = pick_preset(&mut e, Preset::Fix); let run = job_run(&o);
        assert_eq!((run.preset, run.text.as_str()), (Preset::Fix, "helo wrld"));
        assert!(matches!(e.bubble[0].kind, BubbleKind::Rewrite(RewriteRow::Busy(id)) if id == run.req));
        e.on_reply(Reply::Rewritten(run.req, Ok("hello world".into())));
        assert_eq!(labels(&e), ["hello world"]);
        let o = tab(&mut e); assert!(o.swallow);
        assert_eq!(o.actions, vec![Action::HideBubble, Action::Rewrite(Job::Paste("hello world".into()))]);
        assert!(!e.bubble_visible());
        assert!(types_only_a_tab(&tab(&mut e)), "the session is over: Tab is a tab again");
    }
    /// Tab pressed and held over a selection until the rows open, with the worker answering while it is still down.
    fn hold_tab_open(e: &mut Engine, sel: &str) {
        let t = Instant::now();
        assert!(e.on_key(Key::Tab).swallow);
        e.tab_at = Some(t);
        let o = e.on_idle(t + e.opts.tab_hold);
        let id = match o.iter().find_map(|a| match a { Action::Rewrite(Job::Capture(id, _)) => Some(*id), _ => None }) { Some(id) => id, None => panic!("the hold opens a capture: {o:?}") };
        e.on_reply(captured(id, Captured::Text(sel.into())));
        assert!(e.bubble_visible(), "the rows are up while Tab is still held");
    }
    fn applies(o: &Outcome) -> bool { o.actions.iter().any(|a| matches!(a, Action::Rewrite(Job::Paste(_) | Job::Run(_)) | Action::Replace { .. })) }
    #[test] fn holding_tab_only_opens_the_rows_and_its_release_applies_nothing() {
        let Some(mut e) = engine() else { return };
        hold_tab_open(&mut e, "l;ylfu");
        let rows = e.bubble.clone();
        // the key repeats of the Tab still down, then its release: the rows stay, nothing is applied
        for _ in 0..10 { let o = e.on_key(Key::Tab); assert!(o.swallow); assert!(!applies(&o), "{o:?}"); }
        let o = e.on_key(Key::TabUp); assert!(o.swallow); assert!(!applies(&o), "{o:?}");
        assert_eq!(e.bubble, rows, "the same rows, still up");
        assert!(e.on_idle(Instant::now() + Duration::from_secs(5)).iter().all(|a| !matches!(a, Action::Rewrite(_))), "the hold does not start over");
        // a fresh Tab is the confirm: it applies the highlighted row
        assert!(e.on_key(Key::Tab).swallow);
        let o = e.on_key(Key::TabUp);
        assert!(o.actions.iter().any(|a| matches!(a, Action::Rewrite(Job::Paste(t)) if t == "สวัสดี")), "{o:?}");
    }
    #[test] fn held_tab_rows_confirm_with_enter_or_the_arrows_and_cancel_with_esc_or_focus_loss() {
        let Some(mut e) = engine() else { return };
        hold_tab_open(&mut e, "l;ylfu");
        e.on_key(Key::TabUp);
        let o = e.on_key(Key::Boundary(Boundary::Enter)); assert!(o.swallow);
        assert!(o.actions.iter().any(|a| matches!(a, Action::Rewrite(Job::Paste(t)) if t == "สวัสดี")), "Enter confirms: {o:?}");
        hold_tab_open(&mut e, "l;ylfu");
        e.on_key(Key::TabUp);
        assert_eq!(e.on_key(Key::Arrow(Arrow::Up)).actions, vec![Action::Focus(Rail::Arrows)], "Up goes into the rail");
        let o = e.on_key(Key::Arrow(Arrow::Up));
        assert!(o.actions.iter().any(|a| matches!(a, Action::Rewrite(Job::Paste(t)) if t == "สวัสดี")), "Up again picks: {o:?}");
        hold_tab_open(&mut e, "l;ylfu");
        let o = e.on_key(Key::Esc); assert!(o.swallow); assert!(!applies(&o)); assert!(!e.bubble_visible(), "Esc while Tab is still down cancels");
        assert!(!applies(&e.on_key(Key::TabUp)));
        hold_tab_open(&mut e, "l;ylfu");
        let a = e.on_focus(false); assert!(!applies(&Outcome { swallow: false, actions: a })); assert!(!e.bubble_visible(), "focus leaving cancels");
        assert!(!applies(&e.on_key(Key::TabUp)));
    }
    #[test] fn rewrite_select_next_or_click_picks_translate() {
        let Some(mut e) = engine() else { return };
        // the swap back to the keys, Fix typos, Translate
        let id = start(&mut e); e.on_reply(captured(id, Captured::Text("สวัสดี".into())));
        assert_eq!(e.on_key(Key::SelectNext).actions, vec![Action::Select(1)]);
        assert_eq!(e.on_key(Key::SelectNext).actions, vec![Action::Select(2)]);
        assert_eq!(job_run(&tab(&mut e)).preset, Preset::Translate);
        e.on_key(Key::Esc);
        let id = start(&mut e); e.on_reply(captured(id, Captured::Text("สวัสดี".into())));
        let run = job_run(&e.on_key(Key::Hotkey(Hotkey::Accept(2))));
        assert_eq!((run.preset, run.text.as_str()), (Preset::Translate, "สวัสดี"));
    }
    #[test] fn rewrite_typing_cancels_pending_and_late_result_is_ignored() {
        let Some(mut e) = engine() else { return };
        let run = pending(&mut e, "helo");
        let o = e.on_key(Key::Char('a'));
        assert!(!o.swallow); assert_eq!(o.actions, vec![Action::HideBubble]);
        assert_eq!(e.on_reply(Reply::Rewritten(run.req, Ok("hello".into()))), vec![]);
        assert!(!e.bubble_visible());
    }
    #[test] fn rewrite_space_cancels_choosing() {
        let Some(mut e) = engine() else { return };
        let id = start(&mut e); e.on_reply(captured(id, Captured::Text("helo".into())));
        let o = e.on_key(Key::Boundary(Boundary::Space));
        assert!(!o.swallow); assert_eq!(o.actions, vec![Action::HideBubble]);
    }
    #[test] fn rewrite_esc_while_capturing_drops_capture() {
        let Some(mut e) = engine() else { return };
        let id = start(&mut e);
        let o = e.on_key(Key::Esc); assert!(!o.swallow, "nothing on screen to dismiss: Esc reaches the app");
        assert_eq!(e.on_reply(captured(id, Captured::Text("helo".into()))), vec![]);
        assert!(!e.bubble_visible());
    }
    #[test] fn rewrite_newer_request_wins() {
        let Some(mut e) = engine() else { return };
        let old = pending(&mut e, "one");
        e.on_key(Key::Esc);
        let id = start(&mut e);
        e.on_reply(captured(id, Captured::Text("two".into())));
        assert_eq!(e.on_reply(Reply::Rewritten(old.req, Ok("ONE".into()))), vec![]);
        assert_eq!(presets(&e), Preset::ALL);
        let new = job_run(&pick_preset(&mut e, Preset::Fix));
        assert_eq!(e.on_reply(Reply::Rewritten(old.req, Ok("ONE".into()))), vec![], "a reply for the earlier run never matches the newer one");
        e.on_reply(Reply::Rewritten(new.req, Ok("TWO".into())));
        assert_eq!(labels(&e), ["TWO"]);
    }
    #[test] fn rewrite_failure_shows_notice_and_tab_dismisses() {
        let Some(mut e) = engine() else { return };
        let run = pending(&mut e, "helo");
        e.on_reply(Reply::Rewritten(run.req, Err(Failure::Rejected)));
        assert_eq!(labels(&e), ["The API key was rejected"]);
        let o = tab(&mut e); assert!(o.swallow); assert_eq!(o.actions, vec![Action::HideBubble]);
    }
    /// Ctrl+Opt+R and the worker's answer: the labels that come up.
    fn options(e: &mut Engine, sel: Captured) -> Vec<String> { let id = start(e); e.on_reply(captured(id, sel)); labels(e) }
    fn presets(e: &Engine) -> Vec<Preset> {
        e.bubble.iter().filter_map(|b| match b.kind {
            BubbleKind::Rewrite(RewriteRow::Preset(p, _)) => Some(p),
            _ => None,
        }).collect()
    }
    fn selection_options(e: &mut Engine, text: &str, local: &[&str]) {
        options(e, Captured::Text(text.into()));
        assert_eq!(presets(e), Preset::ALL);
        let labels: Vec<_> = e.bubble.iter().filter(|b| b.reason().is_some()).map(|b| b.label.as_str()).collect();
        assert_eq!(labels, local);
    }
    fn pending_finish(e: &mut Engine, text: &str) -> Run {
        let id = start(e);
        let actions = e.on_reply(Reply::Captured { id, sel: Captured::Text(text.into()), has_key: false, local: true });
        assert!(!actions.iter().any(|a| matches!(a, Action::Rewrite(_))));
        assert_eq!(presets(e), [Preset::Finish]);
        let index = e.bubble.iter().position(|b| matches!(b.kind, BubbleKind::Rewrite(RewriteRow::Preset(Preset::Finish, _)))).unwrap();
        let run = job_run(&e.on_key(Key::Hotkey(Hotkey::Accept(index))));
        assert_eq!((run.preset, run.text.as_str()), (Preset::Finish, text));
        assert!(matches!(e.bubble[0].kind, BubbleKind::Rewrite(RewriteRow::Busy(id)) if id == run.req));
        run
    }
    #[test] fn finish_requires_an_explicit_request_then_preview_acceptance() {
        let Some(mut e) = engine() else { return };
        for enter in [false, true] {
            let run = pending_finish(&mut e, "hello");
            assert_eq!(tab(&mut e), Outcome { swallow: true, actions: vec![] });
            let actions = e.on_reply(Reply::Rewritten(run.req, Ok("hello world.".into())));
            assert!(!actions.iter().any(|a| matches!(a, Action::Rewrite(_))));
            assert!(matches!(&e.bubble[0].kind, BubbleKind::Rewrite(RewriteRow::Result(text)) if text == "hello world."));
            let accepted = if enter { e.on_key(Key::Boundary(Boundary::Enter)) } else { tab(&mut e) };
            assert!(accepted.swallow);
            assert_eq!(accepted.actions, vec![Action::HideBubble, Action::Rewrite(Job::Paste("hello world.".into()))]);
            assert!(!e.bubble_visible());
        }
    }
    #[test] fn finish_cancellation_ignores_late_replies_and_preserves_new_requests() {
        let Some(mut e) = engine() else { return };
        for key in [Some(Key::Esc), Some(Key::Char('x')), Some(Key::Backspace), None] {
            let old = pending_finish(&mut e, "hello");
            match key { Some(k) => { e.on_key(k); }, None => { e.reset(); } }
            assert!(!e.bubble_visible());
            assert!(e.on_reply(Reply::Rewritten(old.req, Ok("hello world.".into()))).is_empty());
            let new = pending_finish(&mut e, "hello again");
            assert_ne!(old.req, new.req);
            assert!(e.on_reply(Reply::Rewritten(old.req, Ok("hello world.".into()))).is_empty());
            assert!(matches!(e.bubble[0].kind, BubbleKind::Rewrite(RewriteRow::Busy(id)) if id == new.req));
            e.on_reply(Reply::Rewritten(new.req, Ok("hello again friend.".into())));
            assert!(matches!(&e.bubble[0].kind, BubbleKind::Rewrite(RewriteRow::Result(text)) if text == "hello again friend."));
            e.reset();
        }
    }
    #[test] fn a_preset_shows_only_when_what_it_runs_on_is_set_up() {
        let Some(mut e) = engine() else { return };
        let offer = |e: &mut Engine, has_key: bool, local: bool| {
            let id = start(e); e.on_reply(Reply::Captured { id, sel: Captured::Text("hello world".into()), has_key, local });
            let p = presets(e); e.on_key(Key::Esc); p
        };
        assert_eq!(offer(&mut e, false, false), [], "no key and no local model: no AI rows at all, only the local ones");
        assert_eq!(offer(&mut e, true, false), [Preset::Fix, Preset::Translate], "Finish sentence locally needs Ollama with the model");
        assert_eq!(offer(&mut e, false, true), [Preset::Finish]);
        assert_eq!(offer(&mut e, true, true), Preset::ALL);
    }
    #[test] fn finish_sentence_locally_has_its_own_switch() {
        let Some(mut e) = engine() else { return };
        let looks_for = |e: &mut Engine| { let o = e.on_key(Key::Hotkey(Hotkey::Rewrite)); e.on_key(Key::Esc);
            match o.actions.last() { Some(Action::Rewrite(Job::Capture(_, tag))) => tag.clone(), a => panic!("{a:?}") } };
        // off (the default): the worker does not even look for the model, so a ready Ollama never brings the row up
        assert!(!e.rewrite.local_finish);
        assert_eq!(looks_for(&mut e), "", "switched off: nothing to look for");
        // on: the configured model is looked for, and the row follows whether it is ready
        e.apply_settings(SettingsCmd::SetRewrite(rewrite::Config { local_finish: true, ..e.rewrite.clone() }));
        assert_eq!(looks_for(&mut e), e.rewrite.local_model);
        let offer = |e: &mut Engine, local: bool| { let id = start(e); e.on_reply(Reply::Captured { id, sel: Captured::Text("hello world".into()), has_key: true, local }); let p = presets(e); e.on_key(Key::Esc); p };
        assert_eq!(offer(&mut e, true), Preset::ALL, "on and ready");
        assert_eq!(offer(&mut e, false), [Preset::Fix, Preset::Translate], "on but Ollama or the model missing");
        // AI rewriting off: nothing looked for, whatever the switch says
        e.rewrite.enabled = false;
        let o = e.on_key(Key::Hotkey(Hotkey::Rewrite));
        assert!(matches!(o.actions.last(), Some(Action::Rewrite(Job::Capture(_, tag))) if tag.is_empty()));
    }
    #[test] fn disabled_ai_never_offers_finish_with_or_without_a_key() {
        let Some(mut e) = engine() else { return };
        e.rewrite.enabled = false;
        for has_key in [false, true] {
            let id = start(&mut e);
            e.on_reply(Reply::Captured { id, sel: Captured::Text("hello world".into()), has_key, local: has_key });
            assert!(presets(&e).is_empty());
            assert!(matches!(e.bubble.as_slice(), [BubbleItem { kind: BubbleKind::Rewrite(RewriteRow::Swap(..)), .. }]), "only the layout swap");
            e.reset();
        }
    }
    #[test] fn nothing_selected_offers_the_word_being_typed() {
        let Some(mut e) = engine_typo() else { return };
        let mut log = vec![];
        feed(&mut e, &mut log, "l;ylfu");
        assert_eq!(options(&mut e, Captured::NoSelection), ["สวัสดี"]);
        log.push((None, tab(&mut e)));
        assert_eq!(screen(&log), "สวัสดี");
        hot(&mut e, &mut log, Hotkey::Undo);
        assert_eq!(screen(&log), "l;ylfu", "applied as a mid-word conversion, so it undoes back to the keys");
    }
    #[test] fn the_word_rows_go_when_the_word_changes() {
        let Some(mut e) = engine_typo() else { return };
        typ(&mut e, "l;ylfu");
        assert_eq!(options(&mut e, Captured::NoSelection), ["สวัสดี"]);
        assert_eq!(e.on_key(Key::Char('j')), Outcome { swallow: false, actions: vec![Action::HideBubble] });
    }
    #[test] fn nothing_selected_brings_back_a_dismissed_word() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false; e.speller = Some(Box::new(FakeSpeller));
        let mut log = vec![];
        feed(&mut e, &mut log, "is ths ");
        e.on_key(Key::Esc); assert!(!e.bubble_visible());
        assert_eq!(options(&mut e, Captured::NoSelection), ["this", "the"]);
        log.push((None, tab(&mut e)));
        assert_eq!(screen(&log), "is this ");
    }
    #[test] fn held_tab_fixes_the_word_being_typed() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false; e.speller = Some(Box::new(FakeSpeller));
        let mut log = vec![];
        feed(&mut e, &mut log, "is ths");
        log.push((None, e.on_key(Key::Tab)));
        let a = tick_after(&mut e, TAB_HOLD); let id = match a.iter().find_map(|a| if let Action::Rewrite(Job::Capture(id, _)) = a { Some(*id) } else { None }) { Some(id) => id, None => panic!("{a:?}") };
        assert!(!a.iter().any(|a| matches!(a, Action::Replace { .. })), "the hold types no Tab: {a:?}");
        log.push((None, Outcome { swallow: false, actions: a.clone() }));
        log.push((None, Outcome { swallow: false, actions: e.on_reply(captured(id, Captured::NoSelection)) }));
        assert_eq!(labels(&e), ["this", "the"]);
        log.push((None, e.on_key(Key::TabUp)));
        log.push((None, tab(&mut e)));
        assert_eq!(screen(&log), "is this", "the fix replaces the word, nothing before it");
    }
    #[test] fn nothing_selected_fixes_the_spelling_of_the_buffer() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false; e.speller = Some(Box::new(FakeSpeller));
        let mut log = vec![];
        feed(&mut e, &mut log, "is ths");
        assert_eq!(options(&mut e, Captured::NoSelection), ["this", "the"]);
        log.push((None, e.on_key(Key::Hotkey(Hotkey::Accept(1)))));
        assert_eq!(screen(&log), "is the");
        feed(&mut e, &mut log, "x");
        assert_eq!((screen(&log).as_str(), e.buffer()), ("is thex", "thex"), "the fixed word is still the word being typed");
    }
    #[test] fn nothing_selected_offers_english_typed_on_the_thai_layout() {
        let Some(mut e) = engine_typo() else { return };
        typ(&mut e, "i dont "); e.set_thai_active(true); e.reset(); e.set_thai_active(true);
        let mut log = vec![];
        for c in "know".chars() { log.push((en_to_th(&c.to_string()).chars().next(), e.on_key(Key::Char(c)))); }
        assert_eq!(screen(&log), "าืนไ");
        assert_eq!(options(&mut e, Captured::NoSelection), ["know"], "no Thai spelling for what is clearly English");
        log.push((None, tab(&mut e)));
        assert_eq!(screen(&log), "know");
    }
    #[test] fn nothing_selected_after_a_conversion_offers_the_undo() {
        let Some(mut e) = engine_typo() else { return };
        let mut log = vec![];
        feed(&mut e, &mut log, "l;ylfu \t");
        assert_eq!(screen(&log), "สวัสดี ");
        assert_eq!(options(&mut e, Captured::NoSelection), ["l;ylfu"]);
        log.push((None, tab(&mut e)));
        assert_eq!(screen(&log), "l;ylfu ");
    }
    #[test] fn nothing_selected_and_nothing_to_offer_says_so() {
        let Some(mut e) = engine() else { return };
        assert_eq!(options(&mut e, Captured::NoSelection), ["Select text or type a word first"]);
        e.on_key(Key::Esc);
        assert_eq!(options(&mut e, Captured::Text(" \n ".into())), ["Select text or type a word first"], "a blank selection is no selection");
        e.on_key(Key::Esc);
        typ(&mut e, "hello ");
        assert_eq!(options(&mut e, Captured::NoSelection), ["No suggestions"]);
        e.on_key(Key::Esc);
        typ(&mut e, "hello\n");
        assert_eq!(options(&mut e, Captured::NoSelection), ["Select text or type a word first"], "the word is on the line above");
    }
    #[test] fn a_selection_typed_on_the_wrong_layout_is_offered_converted() {
        let Some(mut e) = engine_typo() else { return };
        // a flip the detector is sure of is the whole swap: one row
        selection_options(&mut e, "l;ylfu", &["สวัสดี"]);
        let o = tab(&mut e);
        assert_eq!(o, Outcome { swallow: true, actions: vec![Action::HideBubble, Action::Rewrite(Job::Paste("สวัสดี".into()))] });
        selection_options(&mut e, &en_to_th("i dont know"), &["i dont know"]);
        e.on_key(Key::Esc);
        // only some words flipped: that first, then every word swapped
        selection_options(&mut e, "l;ylfu world\n", &["สวัสดี world\n", "สวัสดี ไนพสก\n"]);
    }
    #[test] fn the_layout_swap_is_offered_for_any_selection_gibberish_included() {
        let Some(mut e) = engine_typo() else { return };
        // keys mashed on the wrong layout and Thai no dictionary knows: no detector would flip them, the swap still does
        for (text, swap) in [("asdfjkl;", en_to_th("asdfjkl;")), ("qwpzxv", en_to_th("qwpzxv")), ("ฟหกด", "asdf".into()), ("l;ylfu", "สวัสดี".into()), ("สวัสดี", "l;ylfu".into())] {
            let swap = swap.as_str();
            assert_eq!(swap_layout(text).as_deref(), Some(swap), "{text}");
            options(&mut e, Captured::Text(text.into()));
            assert!(e.bubble.iter().any(|b| matches!(&b.kind, BubbleKind::Rewrite(RewriteRow::Fixed(Reason::Layout(_), t) | RewriteRow::Swap(_, t)) if t == swap)), "{text}: {:?}", labels(&e));
            e.on_key(Key::Esc);
        }
        // mixed: each word to its other layout, the spacing kept; then back again
        assert_eq!(swap_layout("hello  สวัสดี\n").as_deref(), Some("้ำสสน  l;ylfu\n"));
        assert_eq!(swap_layout(&swap_layout("l;ylfu asdf").unwrap()).as_deref(), Some("l;ylfu asdf"), "a swap undoes itself");
        assert_eq!(swap_layout("  "), None);
        assert_eq!(swap_layout("1234, 56"), None, "no letters: nothing typed on the wrong layout");
    }
    #[test] fn rewrite_labels_fit_the_rail_and_the_rows_paste_the_whole_text() {
        let Some(mut e) = engine() else { return };
        e.rewrite.enabled = false;
        let long = "asdf ".repeat(20);
        options(&mut e, Captured::Text(long.clone()));
        assert_eq!(e.bubble[0].label.chars().count(), rewrite::RAIL_PREVIEW_CHARS, "cut to a rail button, with an ellipsis");
        assert!(e.bubble[0].label.ends_with('…'));
        assert_eq!(tab(&mut e).actions, vec![Action::HideBubble, Action::Rewrite(Job::Paste(swapped(&long)))]);
        e.opts.bubble = BubbleLayout::Vertical;
        options(&mut e, Captured::Text(long.clone()));
        assert_eq!(e.bubble[0].label, swapped(&long), "stacked rows have room for it");
    }
    #[test] fn the_rewrite_rail_takes_the_arrow_keys_as_the_suggestion_rail_does() {
        let Some(mut e) = engine_typo() else { return };
        e.speller = Some(Box::new(FakeSpeller));
        options(&mut e, Captured::Text("is ths".into()));
        assert_eq!(e.on_key(Key::Arrow(Arrow::Up)).actions, vec![Action::Focus(Rail::Arrows)]);
        assert_eq!(e.on_key(Key::Arrow(Arrow::Right)).actions, vec![Action::Select(1)]);
        assert_eq!(e.on_key(Key::Arrow(Arrow::Left)).actions, vec![Action::Select(0)]);
        assert_eq!(e.on_key(Key::Arrow(Arrow::Right)).actions, vec![Action::Select(1)]);
        let o = e.on_key(Key::Boundary(Boundary::Enter)); assert!(o.swallow);
        assert_eq!(o.actions, vec![Action::HideBubble, Action::Rewrite(Job::Paste(swapped("is ths")))], "Enter applies the highlighted one");
    }
    #[test] fn the_swap_goes_first_when_it_is_all_there_is_and_tab_applies_it() {
        let Some(mut e) = engine() else { return };
        e.rewrite.enabled = false;
        options(&mut e, Captured::Text("asdfjkl;".into()));
        assert_eq!(labels(&e), [en_to_th("asdfjkl;")]);
        assert_eq!(e.bubble[0].reason(), Some(Reason::Layout(InputLang::Thai)), "it says it becomes Thai");
        assert_eq!(tab(&mut e).actions, vec![Action::HideBubble, Action::Rewrite(Job::Paste(en_to_th("asdfjkl;")))]);
    }
    #[test] fn a_selection_with_typos_is_offered_fixed() {
        let Some(mut e) = engine_typo() else { return };
        e.speller = Some(Box::new(FakeSpeller));
        // the fix first, then the layout swap
        for (text, fixed) in [("is ths", "is this"), ("รานอาหาร", "ร้านอาหาร"), ("ขอบคุนมาก ประเทษไทย\n", "ขอบคุณมาก ประเทศไทย\n")] {
            selection_options(&mut e, text, &[fixed, swapped(text).as_str()]);
            e.on_key(Key::Esc);
        }
    }
    #[test] fn each_selection_row_says_what_it_fixes() {
        let Some(mut e) = engine_typo() else { return };
        e.speller = Some(Box::new(FakeSpeller));
        let reasons = |e: &Engine| e.bubble.iter().map(BubbleItem::reason).collect::<Vec<_>>();
        options(&mut e, Captured::Text("l;ylfu".into()));
        assert_eq!(reasons(&e), [Some(Reason::Layout(InputLang::Thai)), None, None, None], "to Thai, then the AI rows");
        e.on_key(Key::Esc);
        options(&mut e, Captured::Text(en_to_th("i dont know")));
        assert_eq!(reasons(&e), [Some(Reason::Layout(InputLang::Latin)), None, None, None], "back to the English keys");
        e.on_key(Key::Esc);
        options(&mut e, Captured::Text("is ths".into()));
        assert_eq!(reasons(&e), [Some(Reason::Typo), Some(Reason::Layout(InputLang::Thai)), None, None, None], "the fix, the swap, the AI rows");
    }
    #[test] fn the_bubble_lists_conversions_then_typo_fixes_then_completions() {
        let Some(mut e) = engine() else { return };
        let item = |label: &str, kind| BubbleItem { label: label.into(), kind };
        let (done, fix, flip) = (item("hello", BubbleKind::Complete { typed: "hel".into(), insert: "hello".into() }),
            item("help", BubbleKind::Typo { word: "help".into() }), item("สวัสดี", BubbleKind::Convert { typed: "l;ylfu".into(), thai: "สวัสดี".into() }));
        let mut a = vec![];
        e.show(vec![done.clone(), fix.clone(), flip.clone()], &mut a);
        assert_eq!(a, vec![Action::ShowBubble(vec![flip, fix, done])], "Tab, the digits and clicks count in this order");
    }
    #[test] fn a_correct_selection_gets_ai_rows_and_finish_needs_no_key() {
        let Some(mut e) = engine_typo() else { return };
        e.speller = Some(Box::new(FakeSpeller));
        // nothing to fix: only the layout swap, which is always offered
        for text in ["hello world", "สวัสดีครับ ยินดีที่ได้รู้จัก", "วันนี้อากาศดีมากเลยนะ"] {
            let label = e.rewrite_label(&swapped(text));
            selection_options(&mut e, text, &[label.as_str()]);
            e.on_key(Key::Esc);
        }
        let id = start(&mut e); e.on_reply(Reply::Captured { id, sel: Captured::Text("hello world".into()), has_key: false, local: true });
        assert_eq!(presets(&e), [Preset::Finish]);
        assert_eq!(e.bubble.len(), 2);
        e.on_key(Key::Esc);
        let id = start(&mut e); e.on_reply(Reply::Captured { id, sel: Captured::Text("is ths".into()), has_key: false, local: true });
        assert_eq!(presets(&e), [Preset::Finish]);
        assert_eq!(e.bubble.len(), 3);
        assert!(matches!(&e.bubble[0].kind, BubbleKind::Rewrite(RewriteRow::Fixed(Reason::Typo, text)) if text == "is this"));
        assert!(matches!(&e.bubble[1].kind, BubbleKind::Rewrite(RewriteRow::Swap(InputLang::Thai, _))), "the swap after the spelling fix");
    }
    #[test] fn enter_applies_a_fix_offered_by_ctrl_opt_r() {
        let Some(mut e) = engine() else { return };
        typ(&mut e, "l;ylfu ");
        let id = start(&mut e); e.on_reply(captured(id, Captured::NoSelection));
        assert_eq!(labels(&e)[0], "สวัสดี");
        let o = e.on_key(Key::Boundary(Boundary::Enter));
        assert!(o.swallow, "Enter confirms instead of typing a newline");
        assert_eq!(o.actions[0], Action::Replace { delete: 7, insert: "สวัสดี ".into(), then: None });
        assert!(!e.bubble_visible());
        e.reset();
        let id = start(&mut e); e.on_reply(captured(id, Captured::Text("l;ylfu".into())));
        assert_eq!(labels(&e)[0], "สวัสดี");
        let o = e.on_key(Key::Boundary(Boundary::Enter));
        assert!(o.swallow); assert!(o.actions.contains(&Action::Rewrite(Job::Paste("สวัสดี".into()))), "{:?}", o.actions);
    }
    #[test] fn enter_is_a_newline_over_other_bubbles_and_notices() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        typ(&mut e, "hel"); assert!(e.bubble_visible());
        let o = e.on_key(Key::Boundary(Boundary::Enter));
        assert!(!o.swallow, "a completion bubble: Enter is the user's newline");
        e.reset();
        let id = start(&mut e); e.on_reply(captured(id, Captured::NoSelection));
        assert_eq!(labels(&e), ["Select text or type a word first"]);
        let o = e.on_key(Key::Boundary(Boundary::Enter));
        assert!(!o.swallow, "a notice offers nothing to confirm");
    }
    #[test] fn with_rewrite_off_a_selection_gets_the_local_rows() {
        let Some(mut e) = engine_typo() else { return };
        e.speller = Some(Box::new(FakeSpeller)); e.rewrite.enabled = false;
        assert_eq!(options(&mut e, Captured::Text("is ths".into())), ["is this", swapped("is ths").as_str()]);
        e.on_key(Key::Esc);
        assert_eq!(options(&mut e, Captured::Text("hello world".into())), [swapped("hello world")]);
        e.on_key(Key::Esc);
        assert_eq!(options(&mut e, Captured::Text("1234 🙂".into())), ["No suggestions"], "nothing with a key on the other layout");
    }
    #[test] fn a_long_selection_skips_the_local_rows() {
        let Some(mut e) = engine() else { return };
        let long = "l;ylfu ".repeat(50);
        let swap = rewrite::preview(&swapped(&long), rewrite::RAIL_PREVIEW_CHARS);
        selection_options(&mut e, &long, &[swap.as_str()]);
    }
    #[test] fn rewrite_secure_refuses_silently() {
        let Some(mut e) = engine() else { return };
        let id = start(&mut e);
        assert_eq!(e.on_reply(captured(id, Captured::Secure)), vec![]);
        assert!(types_only_a_tab(&tab(&mut e)), "no session left");
    }
    #[test] fn rewrite_off_still_captures_and_paused_passes_hotkey() {
        let Some(mut e) = engine() else { return };
        e.rewrite.enabled = false;
        start(&mut e);
        e.on_key(Key::Esc); e.on_key(Key::Hotkey(Hotkey::TogglePause));
        assert_eq!(e.on_key(Key::Hotkey(Hotkey::Rewrite)), Outcome { swallow: false, actions: vec![] });
    }
    #[test] fn rewrite_autorepeat_does_not_restart() {
        let Some(mut e) = engine() else { return };
        let id = start(&mut e);
        assert_eq!(e.on_key(Key::Hotkey(Hotkey::Rewrite)), Outcome { swallow: true, actions: vec![] });
        e.on_reply(captured(id, Captured::Text("helo".into())));
        assert_eq!(presets(&e), Preset::ALL);
    }
    #[test] fn rewrite_tab_while_pending_keeps_waiting() {
        let Some(mut e) = engine() else { return };
        let run = pending(&mut e, "helo");
        assert_eq!(tab(&mut e), Outcome { swallow: true, actions: vec![] });
        assert!(matches!(e.bubble[0].kind, BubbleKind::Rewrite(RewriteRow::Busy(id)) if id == run.req));
        e.on_reply(Reply::Rewritten(run.req, Ok("hello".into())));
        assert_eq!(labels(&e), ["hello"]);
    }
    #[test] fn rewrite_starts_over_a_suggestion_bubble() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false; e.speller = Some(Box::new(FakeSpeller));
        typ(&mut e, "ths "); assert_eq!(labels(&e), ["this", "the"]);
        let o = e.on_key(Key::Hotkey(Hotkey::Rewrite));
        assert!(matches!(o.actions.as_slice(), [Action::HideBubble, Action::Rewrite(Job::Capture(..))]), "{:?}", o.actions);
    }
    // ---------- word completion ----------
    fn completers(e: &mut Engine, mode: CompleteMode) {
        let c = |ws: &[(&str, f64)]| Completer::new(ws.iter().map(|(w, f)| (w.to_string(), *f)));
        e.thai_comp = Some(c(&[("ภาษา", 10.0), ("ภาษี", 5.0), ("ภาษาไทย", 3.0)]));
        e.en_comp = Some(c(&[("help", 30.0), ("hello", 10.0), ("helmet", 5.0)]));
        e.opts.complete = mode;
        // keys read as typed: in three words, any key one slip from them reads as one of them for sure
        e.opts.slips = None;
    }
    fn keys(th: &str) -> String { typethai_core::reverse::th_text_to_keys(th).unwrap() }
    fn idle(e: &mut Engine, ms: u64) -> Vec<Action> { let t = e.last_key.expect("a key is pending"); e.on_idle(t + Duration::from_millis(ms)) }
    #[test] fn completes_a_wrong_layout_thai_prefix_while_typing() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        let mut log = vec![];
        feed(&mut e, &mut log, &keys("ภาษ"));
        assert_eq!(labels(&e), ["ภาษ", "ภาษา", "ภาษี"]);
        assert_eq!(log[2].1.actions.len(), 1, "one bubble update for the live row and its completions: {:?}", log[2].1.actions);
        assert!(matches!(e.bubble[0].kind, BubbleKind::Live { .. }));
        hot(&mut e, &mut log, Hotkey::Accept(1));
        assert_eq!(log.last().unwrap().1.actions[0], Action::Replace { delete: 3, insert: "ภาษา".into(), then: None });
        assert!(log.last().unwrap().1.actions.contains(&Action::SwitchInput(InputLang::Thai)));
        assert_eq!(e.buffer(), ""); assert_eq!(screen(&log), "ภาษา");
        hot(&mut e, &mut log, Hotkey::Undo);
        assert_eq!(screen(&log), keys("ภาษ")); assert_eq!(e.buffer(), keys("ภาษ"));
    }
    fn applied(delete: usize, insert: &str, then: Option<Boundary>, lang: InputLang) -> Outcome {
        Outcome { swallow: true, actions: vec![Action::Replace { delete, insert: insert.into(), then }, Action::HideBubble, Action::SwitchInput(lang)] }
    }
    const SWALLOWED: Outcome = Outcome { swallow: true, actions: vec![] };
    #[test] fn tab_held_with_a_digit_applies_that_row() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        typ(&mut e, "hel"); assert_eq!(labels(&e), ["help", "hello", "helmet"]);
        assert_eq!(e.on_key(Key::Tab), SWALLOWED, "nothing is applied while Tab is down");
        assert_eq!(e.on_key(Key::Char('2')), applied(0, "lo", None, InputLang::Latin), "the digit is swallowed");
        assert_eq!(e.on_key(Key::TabUp), SWALLOWED, "the release applies nothing more");
        assert_eq!(e.on_key(Key::Char('2')), Outcome::pass(), "a digit after the release is typed");
        assert_eq!(e.buffer(), "hello2", "glued to the applied word, as after any applied completion");
    }
    /// The outcome types a Tab and changes nothing else on screen.
    fn types_only_a_tab(o: &Outcome) -> bool { o.swallow && o.actions.iter().filter(|a| matches!(a, Action::Replace { .. })).eq([&TYPE_TAB]) }
    fn hold_tab(e: &mut Engine) -> Outcome { let o = e.on_key(Key::Tab); e.tab_at = e.tab_at.map(|t| t - TAB_CHORD_MIN); o }
    fn captures(o: &Outcome) -> bool { o.actions.iter().any(|a| matches!(a, Action::Rewrite(Job::Capture(..)))) }
    const TYPE_TAB: Action = Action::Replace { delete: 0, insert: String::new(), then: Some(Boundary::Tab) };
    #[test] fn tab_after_a_word_is_held_and_typed_on_release() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false;
        typ(&mut e, "hello"); assert!(!e.bubble_visible());
        assert_eq!(e.on_key(Key::Tab), SWALLOWED, "held back in case R follows");
        assert_eq!(e.on_key(Key::Tab), SWALLOWED, "auto-repeat while held");
        let o = e.on_key(Key::TabUp); assert!(o.swallow); assert!(o.actions.contains(&TYPE_TAB), "the release types the Tab: {:?}", o.actions);
        // nothing typed yet on the line: held too (a held Tab opens the ⌃⌥R rows on a selection)
        e.reset(); assert_eq!(e.on_key(Key::Tab), SWALLOWED);
    }
    #[test] fn tab_r_opens_the_rewrite_rows() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false;
        typ(&mut e, "hello");
        hold_tab(&mut e);
        let o = e.on_key(Key::Char('r')); assert!(o.swallow); assert!(captures(&o), "Tab+R starts ⌃⌥R: {:?}", o.actions);
        assert_eq!(e.on_key(Key::Tab), SWALLOWED, "auto-repeat after R types nothing");
        assert_eq!(e.on_key(Key::TabUp), SWALLOWED, "the release types no Tab");
        // over the bubble too, instead of applying a row
        e.reset(); e.opts.live = true; typ(&mut e, "l;ylfu"); assert!(e.bubble_visible());
        hold_tab(&mut e);
        let o = e.on_key(Key::Char('R')); assert!(captures(&o)); assert!(!o.actions.iter().any(|a| matches!(a, Action::Replace { .. })), "no row applied");
    }
    /// The timer tick `after` the held Tab went down.
    fn tick_after(e: &mut Engine, after: Duration) -> Vec<Action> { let t = e.tab_at.expect("Tab is down") + after; e.on_idle(t) }
    #[test] fn holding_tab_alone_starts_a_rewrite() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false;
        // nothing typed: the selection case. Every Tab is held
        assert_eq!(e.on_key(Key::Tab), SWALLOWED);
        assert!(!tick_after(&mut e, TAB_HOLD - Duration::from_millis(1)).iter().any(|a| matches!(a, Action::Rewrite(_))), "not yet");
        let a = tick_after(&mut e, TAB_HOLD); assert!(a.iter().any(|a| matches!(a, Action::Rewrite(Job::Capture(..)))), "{a:?}");
        assert!(!a.iter().any(|a| matches!(a, Action::Replace { .. })), "the hold types no Tab: {a:?}");
        assert_eq!(e.on_key(Key::Tab), SWALLOWED, "auto-repeat after the rewrite types nothing");
        assert_eq!(e.on_key(Key::TabUp), SWALLOWED, "the release types no Tab");
        // over the bubble, instead of applying a row on release
        e.reset(); e.opts.live = true; typ(&mut e, "l;ylfu"); assert!(e.bubble_visible());
        e.on_key(Key::Tab);
        let a = tick_after(&mut e, TAB_HOLD); assert!(a.iter().any(|a| matches!(a, Action::Rewrite(Job::Capture(..)))));
        assert!(!a.iter().any(|a| matches!(a, Action::Replace { .. })), "no row applied");
    }
    fn holds(a: &[Action]) -> Vec<&Action> { a.iter().filter(|a| matches!(a, Action::Hold(_))).collect() }
    /// The indicator for the Tab that went down at `t`.
    fn hold_from(t: Instant) -> Action { Action::Hold(Some(Hold { from: t + TAB_CHORD_MIN, full: t + TAB_HOLD })) }
    #[test] fn the_hold_indicator_shows_once_tab_is_held_past_a_tap() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false;
        e.on_key(Key::Tab); let t = e.tab_at.unwrap();
        assert!(holds(&tick_after(&mut e, TAB_CHORD_MIN - Duration::from_millis(1))).is_empty(), "a tap shows nothing");
        assert_eq!(holds(&tick_after(&mut e, TAB_CHORD_MIN)), [&hold_from(t)], "filling from now until the rows open");
        assert!(holds(&tick_after(&mut e, (TAB_CHORD_MIN + TAB_HOLD) / 2)).is_empty(), "shown once");
        assert_eq!(e.on_key(Key::Tab), SWALLOWED, "auto-repeat keeps it");
        let a = tick_after(&mut e, TAB_HOLD);
        assert_eq!(a.first(), Some(&Action::Hold(None)), "gone as the rewrite starts: {a:?}");
        assert!(a.iter().any(|a| matches!(a, Action::Rewrite(Job::Capture(..)))));
        assert!(holds(&e.on_key(Key::TabUp).actions).is_empty(), "already gone");
    }
    #[test] fn the_hold_indicator_goes_on_release_or_another_key() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false;
        e.on_key(Key::Tab); tick_after(&mut e, TAB_CHORD_MIN);
        let o = e.on_key(Key::TabUp);
        assert_eq!(o.actions.first(), Some(&Action::Hold(None)), "released early: {:?}", o.actions);
        assert!(types_only_a_tab(&o), "and the Tab is typed as before");
        typ(&mut e, "hello"); e.on_key(Key::Tab); tick_after(&mut e, TAB_CHORD_MIN);
        let o = e.on_key(Key::Char('a')); assert_eq!(o.actions.first(), Some(&Action::Hold(None)), "typed on");
        hold_tab(&mut e); tick_after(&mut e, TAB_CHORD_MIN);
        let o = e.on_key(Key::Char('r')); assert_eq!(o.actions.first(), Some(&Action::Hold(None)), "Tab+R"); assert!(captures(&o));
        e.on_key(Key::TabUp);
        e.on_key(Key::Tab); tick_after(&mut e, TAB_CHORD_MIN);
        assert_eq!(e.reset().first(), Some(&Action::Hold(None)), "focus moved");
        assert!(holds(&e.reset()).is_empty());
    }
    #[test] fn the_hold_indicator_shows_over_the_bubble_too() {
        let Some(mut e) = engine() else { return };
        typ(&mut e, "l;ylfu"); assert!(e.bubble_visible());
        e.on_key(Key::Tab); let t = e.tab_at.unwrap();
        assert_eq!(holds(&tick_after(&mut e, TAB_CHORD_MIN)), [&hold_from(t)]);
        let o = e.on_key(Key::Char('1')); assert_eq!(o.actions.first(), Some(&Action::Hold(None)), "Tab+1 applies a row");
        assert!(o.actions.iter().any(|a| matches!(a, Action::Replace { .. })));
    }
    #[test] fn hold_progress_fills_from_the_tap_limit_to_the_hold() {
        let t = Instant::now(); let h = Hold { from: t + TAB_CHORD_MIN, full: t + TAB_HOLD };
        assert_eq!((h.progress(t), h.progress(t + TAB_CHORD_MIN), h.progress(t + TAB_HOLD), h.progress(t + TAB_HOLD * 2)), (0.0, 0.0, 1.0, 1.0));
        assert!((h.progress(t + (TAB_CHORD_MIN + TAB_HOLD) / 2) - 0.5).abs() < 1e-6);
    }
    #[test] fn the_hold_follows_its_setting() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false; e.opts.tab_hold = Duration::from_millis(1000);
        e.on_key(Key::Tab); let t = e.tab_at.unwrap();
        let a = tick_after(&mut e, TAB_CHORD_MIN);
        assert_eq!(holds(&a), [&Action::Hold(Some(Hold { from: t + TAB_CHORD_MIN, full: t + Duration::from_millis(1000) }))], "fills towards the setting");
        assert!(!tick_after(&mut e, TAB_HOLD).iter().any(|a| matches!(a, Action::Rewrite(_))), "not at the default");
        assert!(tick_after(&mut e, Duration::from_millis(1000)).iter().any(|a| matches!(a, Action::Rewrite(Job::Capture(..)))));
    }
    #[test] fn the_quickest_hold_still_lets_a_tap_through() {
        // a tap is under the indicator's start, and the quickest hold is past it
        assert!(TAB_HOLD_CHOICES_MS.iter().all(|&ms| Duration::from_millis(ms) > TAB_CHORD_MIN));
        assert_eq!(TAB_HOLD_CHOICES_MS[0], 200);
    }
    #[test] fn a_tab_tap_is_still_a_tab() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false;
        assert_eq!(e.on_key(Key::Tab), SWALLOWED, "held until released, in case it is held");
        assert!(tick_after(&mut e, Duration::from_millis(100)).is_empty());
        assert!(types_only_a_tab(&e.on_key(Key::TabUp)));
        // AI rewrite off: the hold still opens the ⌃⌥R rows (spelling fixes)
        e.rewrite.enabled = false; e.on_key(Key::Tab);
        assert!(tick_after(&mut e, TAB_HOLD).iter().any(|a| matches!(a, Action::Rewrite(Job::Capture(..)))));
    }
    #[test] fn tab_rolled_into_r_types_both() {
        let Some(mut e) = engine() else { return };
        e.opts.live = false;
        typ(&mut e, "hello");
        e.on_key(Key::Tab);
        let o = e.on_key(Key::Char('r'));
        assert!(o.swallow); assert!(!captures(&o), "too quick for a chord");
        let replaces: Vec<&Action> = o.actions.iter().filter(|a| matches!(a, Action::Replace { .. })).collect();
        assert_eq!(replaces, [&TYPE_TAB, &Action::Replace { delete: 0, insert: "r".into(), then: None }], "Tab first, then r");
        assert_eq!(e.buffer(), "r");
        assert_eq!(e.on_key(Key::TabUp), Outcome::pass(), "the late release is not routed");
    }
    #[test] fn tab_with_one_is_tab_alone() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        typ(&mut e, "hel"); e.on_key(Key::SelectNext);
        e.on_key(Key::Tab);
        assert_eq!(e.on_key(Key::Char('1')), applied(0, "p", None, InputLang::Latin), "Tab+1 is row 1");
        e.on_key(Key::TabUp);
        e.reset(); typ(&mut e, "hel");
        e.on_key(Key::Tab);
        assert_eq!(e.on_key(Key::TabUp), applied(0, "p", None, InputLang::Latin));
    }
    #[test] fn tab_alone_applies_the_selected_row_once_on_release() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        typ(&mut e, "hel"); e.on_key(Key::SelectNext);
        for _ in 0..4 { assert_eq!(e.on_key(Key::Tab), SWALLOWED, "auto-repeat neither applies nor types a tab"); }
        assert_eq!(e.on_key(Key::TabUp), applied(0, "lo", None, InputLang::Latin));
        assert_eq!(e.on_key(Key::Tab), SWALLOWED, "with the bubble gone, Tab is a tab again (held for Tab+R)");
        assert!(types_only_a_tab(&e.on_key(Key::TabUp)));
    }
    /// `completers` in Typing mode with a Tab tap that highlights (`TabKey::Highlight`), and `hel` typed: help / hello / helmet.
    fn cycling(e: &mut Engine) {
        completers(e, CompleteMode::Typing); e.opts.tab_key = TabKey::Highlight;
        typ(e, "hel"); assert_eq!(labels(e), ["help", "hello", "helmet"]);
    }
    fn first_replace(o: &Outcome) -> Option<&Action> { o.actions.iter().find(|a| matches!(a, Action::Replace { .. })) }
    #[test] fn a_tab_tap_highlights_and_further_taps_cycle_with_wrap_and_shift_tab_goes_back() {
        let Some(mut e) = engine() else { return };
        cycling(&mut e);
        assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)), "before a Tab tap Space is the app's");
        assert!(!e.is_bubble_key(&Key::TabBack), "and so is Shift+Tab");
        // the first tap moves into the rail on the highlighted option: nothing applied, no tab typed
        assert_eq!(e.on_key(Key::Tab), SWALLOWED);
        assert_eq!(e.on_key(Key::TabUp), Outcome { swallow: true, actions: vec![Action::Focus(Rail::Tab)] });
        assert_eq!(e.selected(), 0); assert_eq!(e.buffer(), "hel");
        let tap = |e: &mut Engine| { let o = tab(e); assert!(o.swallow); assert!(first_replace(&o).is_none(), "{o:?}"); o.actions };
        assert_eq!(tap(&mut e), vec![Action::Select(1)]);
        assert_eq!(tap(&mut e), vec![Action::Select(2)]);
        assert_eq!(tap(&mut e), vec![Action::Select(0)], "wraps to the first");
        assert!(e.is_bubble_key(&Key::TabBack) && e.is_bubble_key(&Key::Boundary(Boundary::Space)));
        assert_eq!(e.on_key(Key::TabBack), Outcome { swallow: true, actions: vec![Action::Select(2)] }, "Shift+Tab wraps back to the last");
        assert_eq!(e.on_key(Key::TabBack), Outcome { swallow: true, actions: vec![Action::Select(1)] });
        // Left / Right move it too, and the rail is still the Tab's
        assert_eq!(e.on_key(Key::Arrow(Arrow::Right)).actions, vec![Action::Select(2)]);
        assert_eq!(e.on_key(Key::Arrow(Arrow::Left)).actions, vec![Action::Select(1)]);
        // Space applies hello and, the word being finished, types the space after it
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(o.swallow, "{o:?}");
        assert_eq!(first_replace(&o), Some(&Action::Replace { delete: 0, insert: "lo".into(), then: Some(Boundary::Space) }), "{o:?}");
        assert!(!e.bubble_visible() || e.selected() == 0); assert_eq!(e.buffer(), "");
        assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)), "the next Space is a space");
    }
    #[test] fn space_without_a_tab_tap_types_a_space_and_shift_tab_is_navigation() {
        let Some(mut e) = engine() else { return };
        cycling(&mut e);
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(!o.swallow, "{o:?}"); assert!(first_replace(&o).is_none(), "{o:?}");
        assert_eq!(e.buffer(), "");
        cycling(&mut e);
        let o = e.on_key(Key::TabBack); assert!(!o.swallow, "Shift+Tab reaches the app (reverse focus): {o:?}");
        assert!(first_replace(&o).is_none()); assert!(!e.bubble_visible());
    }
    #[test] fn enter_or_up_confirm_a_tab_highlight_without_a_space() {
        let Some(mut e) = engine() else { return };
        cycling(&mut e);
        tab(&mut e); tab(&mut e);
        assert_eq!(e.on_key(Key::Boundary(Boundary::Enter)), applied(0, "lo", None, InputLang::Latin));
        e.reset(); cycling(&mut e);
        tab(&mut e); tab(&mut e); tab(&mut e);
        assert_eq!(e.on_key(Key::Arrow(Arrow::Up)), applied(0, "met", None, InputLang::Latin));
    }
    #[test] fn typing_esc_down_or_focus_loss_drop_a_tab_highlight_with_no_change() {
        let Some(mut e) = engine() else { return };
        // a letter leaves the rail and is typed: nothing applied, and the next Space is a space
        cycling(&mut e); tab(&mut e); tab(&mut e);
        let o = e.on_key(Key::Char('p')); assert!(!o.swallow); assert_eq!(o.actions.first(), Some(&Action::Focus(Rail::Out)));
        assert!(first_replace(&o).is_none(), "{o:?}"); assert_eq!(e.buffer(), "help");
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(!o.swallow, "{o:?}"); assert!(first_replace(&o).is_none());
        // Esc closes the rail
        e.reset(); cycling(&mut e); tab(&mut e);
        let o = e.on_key(Key::Esc); assert!(o.swallow); assert!(first_replace(&o).is_none()); assert!(!e.bubble_visible());
        assert!(!e.on_key(Key::Boundary(Boundary::Space)).swallow);
        // Down leaves the rail; the rows stay and Space is a space again
        e.reset(); cycling(&mut e); tab(&mut e);
        assert_eq!(e.on_key(Key::Arrow(Arrow::Down)).actions, vec![Action::Focus(Rail::Out)]);
        assert!(e.bubble_visible()); assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)));
        // focus leaving forgets it all
        e.reset(); cycling(&mut e); tab(&mut e);
        e.on_focus(false); assert!(!e.bubble_visible()); assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)));
    }
    #[test] fn a_tab_rolled_into_the_next_key_is_a_tap() {
        let Some(mut e) = engine() else { return };
        // Tab still down when Space comes: the tap highlights the first option and Space applies it
        cycling(&mut e);
        assert_eq!(e.on_key(Key::Tab), SWALLOWED);
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(o.swallow);
        assert_eq!(first_replace(&o), Some(&Action::Replace { delete: 0, insert: "p".into(), then: Some(Boundary::Space) }), "{o:?}");
        assert!(!applies(&e.on_key(Key::TabUp)));
        // into a letter: nothing applied, the letter is typed
        e.reset(); cycling(&mut e);
        e.on_key(Key::Tab);
        let o = e.on_key(Key::Char('l')); assert!(!o.swallow); assert!(first_replace(&o).is_none(), "{o:?}"); assert_eq!(e.buffer(), "hell");
        assert!(!applies(&e.on_key(Key::TabUp)));
    }
    #[test] fn held_tab_works_the_same_with_tab_cycling() {
        let Some(mut e) = engine() else { return };
        cycling(&mut e);
        e.on_key(Key::Tab);
        assert_eq!(e.on_key(Key::Char('2')), applied(0, "lo", None, InputLang::Latin), "Tab+2 applies row 2");
        assert_eq!(e.on_key(Key::TabUp), SWALLOWED, "the digit used up the Tab");
        // in the rail too
        e.reset(); cycling(&mut e); tab(&mut e);
        e.on_key(Key::Tab);
        assert_eq!(e.on_key(Key::Char('3')), applied(0, "met", None, InputLang::Latin));
        e.on_key(Key::TabUp);
        // with no rail a Tab is still a tab
        e.reset(); typ(&mut e, "hello world");
        if !e.bubble_visible() { assert!(types_only_a_tab(&tab(&mut e))) }
    }
    #[test] fn held_tab_rows_cycle_with_tab_taps_and_confirm_with_space_or_enter() {
        let Some(mut e) = engine() else { return };
        e.opts.tab_key = TabKey::Highlight;
        hold_tab_open(&mut e, "l;ylfu");
        // the repeats and the release apply nothing (as with Tab cycling off)
        for _ in 0..5 { assert!(!applies(&e.on_key(Key::Tab))); }
        assert!(!applies(&e.on_key(Key::TabUp)));
        // a fresh tap highlights instead of applying; Space pastes the highlighted row and types no space
        let o = tab(&mut e); assert!(!applies(&o), "{o:?}"); assert_eq!(o.actions, vec![Action::Focus(Rail::Tab)]);
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(o.swallow);
        assert!(o.actions.iter().any(|a| matches!(a, Action::Rewrite(Job::Paste(t)) if t == "สวัสดี")), "Space confirms: {o:?}");
        assert!(!o.actions.iter().any(|a| matches!(a, Action::Replace { .. })), "no space typed after a paste: {o:?}");
        // Enter confirms whatever the taps highlighted
        hold_tab_open(&mut e, "l;ylfu"); e.on_key(Key::TabUp);
        tab(&mut e); tab(&mut e);
        let picked = e.bubble[e.selected()].clone();
        let o = e.on_key(Key::Boundary(Boundary::Enter)); assert!(o.swallow); assert!(applies(&o), "{o:?} ({picked:?})");
        // without a tap Space is typed over the selection: the rows go, nothing is pasted
        hold_tab_open(&mut e, "l;ylfu"); e.on_key(Key::TabUp);
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(!o.swallow, "{o:?}"); assert!(!applies(&o)); assert!(!e.bubble_visible());
        // Shift+Tab steps back through them, Esc closes them
        hold_tab_open(&mut e, "l;ylfu"); e.on_key(Key::TabUp);
        tab(&mut e);
        let n = e.bubble.len();
        assert_eq!(e.on_key(Key::TabBack).actions, vec![Action::Select(n - 1)]);
        let o = e.on_key(Key::Esc); assert!(o.swallow); assert!(!applies(&o)); assert!(!e.bubble_visible());
    }
    #[test] fn tab_cycling_is_a_setting_on_by_default() {
        assert_eq!(Options::default().tab_key, TabKey::SpaceApplies);
        let Some(mut e) = engine() else { return };
        assert!(e.apply_settings(SettingsCmd::SetTabKey(TabKey::Highlight)));
        assert!(!e.apply_settings(SettingsCmd::SetTabKey(TabKey::Highlight)), "same value is not a change");
        assert_eq!(e.settings_snapshot().tab_key, TabKey::Highlight);
        assert!(e.apply_settings(SettingsCmd::SetTabKey(TabKey::SpaceApplies)));
        assert_eq!(e.settings_snapshot().tab_key, TabKey::SpaceApplies);
        assert!(e.apply_settings(SettingsCmd::SetTabKey(TabKey::Accept)));
        // off: a Tab tap applies, as before
        completers(&mut e, CompleteMode::Typing); typ(&mut e, "hel");
        assert_eq!(tab(&mut e), applied(0, "p", None, InputLang::Latin));
    }
    /// `completers` in Typing mode with `TabKey::SpaceApplies`, and `hel` typed: help / hello / helmet.
    fn space_applies(e: &mut Engine) {
        completers(e, CompleteMode::Typing); e.opts.tab_key = TabKey::SpaceApplies;
        typ(e, "hel"); assert_eq!(labels(e), ["help", "hello", "helmet"]);
    }
    #[test] fn space_applies_the_first_option_with_no_tab() {
        let Some(mut e) = engine() else { return };
        space_applies(&mut e);
        assert!(e.is_bubble_key(&Key::Boundary(Boundary::Space)), "Space is routed to the engine (Thai layout, secure check)");
        assert_eq!(e.selected(), 0);
        // Space applies help and, the word being finished, types the space after it
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(o.swallow, "{o:?}");
        assert_eq!(first_replace(&o), Some(&Action::Replace { delete: 0, insert: "p".into(), then: Some(Boundary::Space) }), "{o:?}");
        assert_eq!(e.buffer(), "");
        // the word is finished: the next Space is a space
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(!o.swallow, "{o:?}"); assert!(first_replace(&o).is_none());
    }
    #[test] fn space_applies_tells_the_bubble_its_keycap_says_space() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing); e.opts.tab_key = TabKey::SpaceApplies;
        typ(&mut e, "he");
        let o = e.on_key(Key::Char('l'));
        let at = |a: &Action| o.actions.iter().position(|x| x == a);
        let (show, hint) = (o.actions.iter().position(|a| matches!(a, Action::ShowBubble(_))), at(&Action::SpaceKey(true)));
        assert!(show.is_some() && hint > show, "the hint follows the new bubble: {o:?}");
        // the next letter keeps a matching bubble up: the hint comes again after its ShowBubble, or not at all
        let o = e.on_key(Key::Char('m'));
        if o.actions.iter().any(|a| matches!(a, Action::ShowBubble(_))) { assert_eq!(o.actions.last(), Some(&Action::SpaceKey(true)), "{o:?}") }
        // a Tab tap moves into the bubble, where the keycap is the rail's
        let o = tab(&mut e); assert!(o.actions.contains(&Action::SpaceKey(false)), "{o:?}");
        // Esc: the bubble goes, nothing more to say
        let o = e.on_key(Key::Esc); assert!(!o.actions.iter().any(|a| matches!(a, Action::SpaceKey(true))), "{o:?}");
        // the other choices never send it
        e.reset(); cycling(&mut e);
        let o = e.on_key(Key::Char('m')); assert!(!o.actions.iter().any(|a| matches!(a, Action::SpaceKey(_))), "{o:?}");
    }
    #[test] fn under_space_applies_tab_moves_straight_to_the_next_option() {
        let Some(mut e) = engine() else { return };
        space_applies(&mut e);
        assert!(!e.is_bubble_key(&Key::TabBack), "before a Tab tap Shift+Tab is the app's");
        // the first tap moves to option 2: nothing applied, no tab typed
        assert_eq!(e.on_key(Key::Tab), SWALLOWED);
        let o = e.on_key(Key::TabUp); assert!(o.swallow); assert!(first_replace(&o).is_none(), "{o:?}");
        assert_eq!(o.actions, vec![Action::Focus(Rail::Tab), Action::Select(1), Action::SpaceKey(false)]);
        assert_eq!(e.selected(), 1); assert_eq!(e.buffer(), "hel");
        let tap = |e: &mut Engine| { let o = tab(e); assert!(o.swallow); assert!(first_replace(&o).is_none(), "{o:?}"); o.actions };
        assert_eq!(tap(&mut e), vec![Action::Select(2)]);
        assert_eq!(tap(&mut e), vec![Action::Select(0)], "wraps to the first");
        assert_eq!(e.on_key(Key::TabBack), Outcome { swallow: true, actions: vec![Action::Select(2)] }, "Shift+Tab wraps back to the last");
        assert_eq!(e.on_key(Key::TabBack), Outcome { swallow: true, actions: vec![Action::Select(1)] });
        // Space applies whatever is highlighted, then the space
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(o.swallow, "{o:?}");
        assert_eq!(first_replace(&o), Some(&Action::Replace { delete: 0, insert: "lo".into(), then: Some(Boundary::Space) }), "{o:?}");
        // Enter applies the Tab's option too
        e.reset(); space_applies(&mut e); tab(&mut e); tab(&mut e);
        assert_eq!(e.on_key(Key::Boundary(Boundary::Enter)), applied(0, "met", None, InputLang::Latin));
        // with one option the first tap stays on it
        e.reset(); typ(&mut e, "helm"); assert_eq!(labels(&e), ["helmet"]);
        assert_eq!(tab(&mut e).actions, vec![Action::Focus(Rail::Tab), Action::SpaceKey(false)]);
        assert_eq!(e.selected(), 0);
    }
    #[test] fn under_space_applies_a_tab_rolled_into_space_applies_option_two() {
        let Some(mut e) = engine() else { return };
        space_applies(&mut e);
        assert_eq!(e.on_key(Key::Tab), SWALLOWED);
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(o.swallow);
        assert_eq!(first_replace(&o), Some(&Action::Replace { delete: 0, insert: "lo".into(), then: Some(Boundary::Space) }), "{o:?}");
        assert!(!applies(&e.on_key(Key::TabUp)));
    }
    #[test] fn under_space_applies_space_is_a_space_where_it_would_take_over_typing() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause); e.opts.tab_key = TabKey::SpaceApplies;
        // no bubble
        typ(&mut e, "hel"); assert!(!e.bubble_visible());
        assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)));
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(!o.swallow); assert!(first_replace(&o).is_none());
        // after Esc
        e.reset(); typ(&mut e, "hel"); idle(&mut e, 600); assert!(e.bubble_visible());
        assert!(e.is_bubble_key(&Key::Boundary(Boundary::Space)), "a pause brought the options: Space applies");
        assert!(e.on_key(Key::Esc).swallow);
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(!o.swallow, "{o:?}"); assert!(first_replace(&o).is_none());
        // the highlighted option is the word as typed
        e.reset(); typ(&mut e, "help");
        let mut a = vec![];
        e.show(vec![BubbleItem { label: "help".into(), kind: BubbleKind::Complete { typed: "help".into(), insert: "help".into() } }], &mut a);
        assert!(e.bubble_visible()); assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)));
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(!o.swallow, "{o:?}"); assert!(first_replace(&o).is_none());
        // the word typed is already a word: `help` with `helpful` up ends as `help`, Tab still reaches `helpful`
        e.reset(); typ(&mut e, "help"); assert!(e.en_comp.as_ref().is_some_and(|c| c.has("help")));
        let mut a = vec![];
        e.show(vec![BubbleItem { label: "helpful".into(), kind: BubbleKind::Complete { typed: "help".into(), insert: "helpful".into() } }], &mut a);
        assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)));
        assert_eq!(tab(&mut e).actions, vec![Action::Focus(Rail::Tab)]);
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(o.swallow);
        assert_eq!(first_replace(&o), Some(&Action::Replace { delete: 0, insert: "ful".into(), then: Some(Boundary::Space) }), "{o:?}");
        // next-word rows after a space: Space types a space; Tab picks one, then Space applies it (no extra space)
        e.reset();
        e.en_comp = Some(Completer::new([("you", 50.0), ("can", 20.0), ("are", 30.0)].map(|(w, f)| (w.to_string(), f))));
        e.en_bigrams = Some(Bigrams::new([("you", "can", 9.0), ("you", "are", 5.0)].map(|(p, n, c)| (p.to_string(), n.to_string(), c))));
        e.set_thai_active(false);
        typ(&mut e, "you "); e.show(vec![], &mut vec![]); idle(&mut e, 600); assert_eq!(labels(&e), ["can", "are"]);
        assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)));
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(!o.swallow, "{o:?}"); assert!(first_replace(&o).is_none());
        e.reset(); typ(&mut e, "you "); e.show(vec![], &mut vec![]); idle(&mut e, 600); assert_eq!(labels(&e), ["can", "are"]);
        assert_eq!(tab(&mut e).actions, vec![Action::Focus(Rail::Tab)], "no option was armed: the first tap highlights option 1");
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(o.swallow);
        assert_eq!(first_replace(&o), Some(&Action::Replace { delete: 0, insert: "can".into(), then: None }), "{o:?}");
    }
    #[test] fn under_space_applies_a_thai_next_word_is_not_applied_by_space() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause); e.opts.tab_key = TabKey::SpaceApplies;
        e.thai_comp = Some(Completer::new([("ภาษา", 10.0), ("ภาษาไทย", 3.0), ("แซ่บ", 4.0), ("แซ่บๆ", 1.0)].map(|(w, f)| (w.to_string(), f))));
        // the run `แซ่บ` with `มาก` after it (as `thai_next_rows` builds it) is a next word; a completion of it is not
        e.set_thai_active(true); typ_th(&mut e, "แซ่บ");
        let typed = e.buffer().to_string();
        let next = BubbleItem { label: "มาก".into(), kind: BubbleKind::Complete { typed: typed.clone(), insert: "แซ่บมาก".into() } };
        let done = BubbleItem { label: "แซ่บๆ".into(), kind: BubbleKind::Complete { typed: typed.clone(), insert: "แซ่บๆ".into() } };
        assert!(!e.finishes_word(&next));
        assert!(!e.finishes_word(&done), "the run already ends on a word: Space ends it");
        // a run that stops mid-word is finished by Space
        e.reset(); e.set_thai_active(true); typ_th(&mut e, "ภาษ");
        let typed = e.buffer().to_string();
        let done = BubbleItem { label: "ภาษา".into(), kind: BubbleKind::Complete { typed, insert: "ภาษา".into() } };
        assert!(e.finishes_word(&done));
        // within a longer run only the word being finished counts: `ภาษ` after `ฉันชอบ` is finished, `ภาษา` is whole
        e.reset(); e.set_thai_active(true); typ_th(&mut e, "ฉันชอบภาษ");
        let row = BubbleItem { label: "ภาษา".into(), kind: BubbleKind::Complete { typed: e.buffer().to_string(), insert: "ฉันชอบภาษา".into() } };
        assert!(e.finishes_word(&row));
        e.reset(); e.set_thai_active(true); typ_th(&mut e, "ฉันชอบภาษา");
        let row = BubbleItem { label: "ภาษาไทย".into(), kind: BubbleKind::Complete { typed: e.buffer().to_string(), insert: "ฉันชอบภาษาไทย".into() } };
        assert!(!e.finishes_word(&row));
        e.set_thai_active(false);
    }
    #[test] fn under_space_applies_cancel_paths_leave_the_text_alone() {
        let Some(mut e) = engine() else { return };
        // a letter: typed, the options follow the word, nothing applied
        space_applies(&mut e);
        let o = e.on_key(Key::Char('l')); assert!(!o.swallow); assert!(first_replace(&o).is_none(), "{o:?}"); assert_eq!(e.buffer(), "hell");
        // after a Tab tap, a letter leaves the rail and is typed
        e.reset(); space_applies(&mut e); tab(&mut e);
        let o = e.on_key(Key::Char('p')); assert!(!o.swallow); assert_eq!(o.actions.first(), Some(&Action::Focus(Rail::Out)));
        assert!(first_replace(&o).is_none(), "{o:?}"); assert_eq!(e.buffer(), "help");
        // Down leaves the rail: the options stay, and Space applies the highlighted one again
        e.reset(); space_applies(&mut e); tab(&mut e);
        assert_eq!(e.on_key(Key::Arrow(Arrow::Down)).actions, vec![Action::Focus(Rail::Out), Action::SpaceKey(true)]);
        assert!(e.is_bubble_key(&Key::Boundary(Boundary::Space)));
        // focus leaving, a click away or an app switch forgets it all
        e.reset(); space_applies(&mut e);
        e.on_focus(false); assert!(!e.bubble_visible()); assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)));
        e.reset(); space_applies(&mut e);
        e.reset(); assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)));
        // a held Tab never applies: its release on the ⌃⌥R rows does nothing, and Space over the selection is typed
        e.reset();
        hold_tab_open(&mut e, "l;ylfu");
        for _ in 0..3 { assert!(!applies(&e.on_key(Key::Tab))); }
        assert!(!applies(&e.on_key(Key::TabUp)));
        assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)), "the ⌃⌥R rows never take Space without a tap");
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(!o.swallow, "{o:?}"); assert!(!applies(&o));
        // after a tap the first option is highlighted (not the second), and Space pastes it
        hold_tab_open(&mut e, "l;ylfu"); e.on_key(Key::TabUp);
        assert_eq!(tab(&mut e).actions, vec![Action::Focus(Rail::Tab)]);
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(o.swallow);
        assert!(o.actions.iter().any(|a| matches!(a, Action::Rewrite(Job::Paste(t)) if t == "สวัสดี")), "{o:?}");
    }
    #[test] fn esc_closes_the_rail_and_only_the_next_key_brings_it_back() {
        let Some(mut e) = engine() else { return };
        // no rail: Esc is the app's (closes its dialog)
        assert!(!e.is_bubble_key(&Key::Esc));
        let o = e.on_key(Key::Esc); assert!(!o.swallow); assert!(first_replace(&o).is_none());
        // a rail, nothing highlighted: Esc takes it down and is swallowed, the text unchanged
        completers(&mut e, CompleteMode::Pause); e.opts.tab_key = TabKey::Highlight;
        typ(&mut e, "hel"); idle(&mut e, 600); assert!(e.bubble_visible());
        assert!(e.is_bubble_key(&Key::Esc));
        let o = e.on_key(Key::Esc); assert!(o.swallow); assert_eq!(o.actions, vec![Action::HideBubble]); assert_eq!(e.buffer(), "hel");
        // pauses do not bring it back
        for s in [1, 2, 5] { let a = e.on_idle(Instant::now() + Duration::from_secs(s)); assert!(!a.iter().any(|a| matches!(a, Action::ShowBubble(_))), "{a:?}"); }
        assert!(!e.bubble_visible());
        // the next-word rows neither
        e.reset();
        e.en_comp = Some(Completer::new([("you", 50.0), ("can", 20.0), ("are", 30.0)].map(|(w, f)| (w.to_string(), f))));
        e.en_bigrams = Some(Bigrams::new([("you", "can", 9.0), ("you", "are", 5.0)].map(|(p, n, c)| (p.to_string(), n.to_string(), c))));
        e.set_thai_active(false);
        typ(&mut e, "you "); e.show(vec![], &mut vec![]); idle(&mut e, 600); assert_eq!(labels(&e), ["can", "are"]);
        let o = e.on_key(Key::Esc); assert!(o.swallow); assert!(!e.bubble_visible());
        for s in [1, 2, 5] { let a = e.on_idle(Instant::now() + Duration::from_secs(s)); assert!(!a.iter().any(|a| matches!(a, Action::ShowBubble(_))), "{a:?}"); }
        // nor the English typed on the Thai layout, which a pause would otherwise offer again
        e.reset(); e.opts.rev_live = 0.5;
        typ_th(&mut e, "าืนไ"); assert!(e.live_visible(), "know, offered mid-word");
        // on the don't-translate list, its keys are offered as the English at every pause
        e.never.insert("know".into());
        let t = e.last_key.expect("typed");
        assert!(e.on_key(Key::Esc).swallow); assert!(!e.bubble_visible());
        let a = e.on_idle(t + Duration::from_millis(600)); assert!(!a.iter().any(|a| matches!(a, Action::ShowBubble(_))), "{a:?}");
        assert!(!e.bubble_visible()); e.set_thai_active(false); e.opts.rev_live = REV_LIVE; e.never.clear();
        // a second Esc, with nothing up, reaches the app
        assert!(!e.on_key(Key::Esc).swallow);
        // typing on: the rows may come again
        typ(&mut e, "c"); idle(&mut e, 600); assert!(e.bubble_visible(), "the next key ends the hush");
        // with a Tab highlight, Esc closes it all the same
        e.reset(); typ(&mut e, "ca"); idle(&mut e, 600); assert!(e.bubble_visible());
        assert_eq!(tab(&mut e).actions, vec![Action::Focus(Rail::Tab)]);
        let o = e.on_key(Key::Esc); assert!(o.swallow); assert!(first_replace(&o).is_none()); assert!(!e.bubble_visible());
    }
    #[test] fn tab_held_with_a_digit_past_the_last_row_does_nothing() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        typ(&mut e, "helm"); assert_eq!(labels(&e), ["helmet"]);
        e.on_key(Key::Tab);
        assert_eq!(e.on_key(Key::Char('3')), SWALLOWED);
        assert_eq!(e.on_key(Key::TabUp), SWALLOWED, "the digit used up the Tab");
        assert_eq!(labels(&e), ["helmet"]); assert_eq!(e.buffer(), "helm");
    }
    #[test] fn ctrl_digit_picks_a_row_when_the_setting_is_on() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        assert!(e.apply_settings(SettingsCmd::SetPickCtrl(true)));
        assert!(!e.apply_settings(SettingsCmd::SetPickCtrl(true)), "same value is not a change");
        assert!(e.settings_snapshot().pick_ctrl);
        typ(&mut e, "hel"); assert_eq!(labels(&e), ["help", "hello", "helmet"]);
        assert!(e.is_bubble_key(&Key::PickRow(1)));
        assert_eq!(e.on_key(Key::PickRow(1)), applied(0, "lo", None, InputLang::Latin));
        assert_eq!(e.buffer(), "");
        typ(&mut e, " helm"); assert_eq!(labels(&e), ["helmet"]);
        assert_eq!(e.on_key(Key::PickRow(2)), SWALLOWED, "past the last row: swallowed, nothing applied");
        assert_eq!((labels(&e), e.buffer()), (vec!["helmet".to_string()], "helm"));
    }
    #[test] fn the_input_badge_setting_is_on_until_turned_off() {
        let Some(mut e) = engine() else { return };
        assert!(e.opts.input_badge && e.settings_snapshot().input_badge);
        assert!(e.apply_settings(SettingsCmd::SetInputBadge(false)));
        assert!(!e.apply_settings(SettingsCmd::SetInputBadge(false)), "same value is not a change");
        assert!(!e.settings_snapshot().input_badge);
        assert!(SettingsCmd::SetInputBadge(true).writes_prefs());
    }
    #[test] fn ctrl_digit_passes_through_when_off_or_without_a_bubble() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        typ(&mut e, "hel"); assert_eq!(labels(&e), ["help", "hello", "helmet"]);
        assert!(!e.is_bubble_key(&Key::PickRow(0)));
        assert_eq!(e.on_key(Key::PickRow(0)), Outcome { swallow: false, actions: vec![Action::HideBubble] }, "off: a shortcut for the app, like any Ctrl key");
        assert_eq!(e.buffer(), "");
        e.apply_settings(SettingsCmd::SetPickCtrl(true));
        typ(&mut e, "hello"); assert!(!e.bubble_visible());
        assert!(!e.is_bubble_key(&Key::PickRow(0)));
        assert_eq!(e.on_key(Key::PickRow(0)), Outcome::pass(), "no bubble: the app gets Ctrl+1");
        assert_eq!(e.buffer(), "");
    }
    #[test] fn digits_are_typed_while_tab_is_held_without_a_bubble() {
        let Some(mut e) = engine() else { return };
        typ(&mut e, "hello"); assert!(!e.bubble_visible());
        assert_eq!(e.on_key(Key::Tab), SWALLOWED, "a plain tab, held for Tab+R");
        let o = e.on_key(Key::Char('2'));
        assert_eq!(o.actions, [TYPE_TAB, Action::Replace { delete: 0, insert: "2".into(), then: None }], "the Tab, then the digit");
        assert_eq!(e.on_key(Key::TabUp), Outcome::pass());
        assert_eq!(e.buffer(), "2");
    }
    #[test] fn a_key_rolled_over_a_held_tab_lands_after_the_applied_row() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        typ(&mut e, "hel"); e.on_key(Key::Tab);
        assert_eq!(e.on_key(Key::Char('s')), applied(0, "ps", None, InputLang::Latin));
        assert_eq!(e.on_key(Key::TabUp), Outcome::pass());
        assert_eq!(e.buffer(), "helps");
        e.reset(); typ(&mut e, "hel"); e.on_key(Key::Tab);
        assert_eq!(e.on_key(Key::Boundary(Boundary::Space)), applied(0, "p", Some(Boundary::Space), InputLang::Latin));
        // a Thai row switches the layout, so the rolled key is its Thai character
        e.reset(); typ(&mut e, &keys("ภาษ")); e.on_key(Key::Tab);
        assert_eq!(e.on_key(Key::Char('k')), applied(3, "ภาษา", None, InputLang::Thai));
        assert!(e.thai_active()); assert_eq!(e.buffer(), keys("ภาษา"));
    }
    fn space_accepts(e: &mut Engine) { assert!(e.apply_settings(SettingsCmd::SetAccept(AcceptKeys::TabOrSpace))); }
    fn plain_space(o: &Outcome) -> bool { !o.swallow && !o.actions.iter().any(|a| matches!(a, Action::Replace { .. })) }
    #[test] fn space_applies_a_live_row_and_types_the_space_once() {
        let Some(mut e) = engine() else { return };
        space_accepts(&mut e);
        let mut log = vec![];
        feed(&mut e, &mut log, "l;ylfu");
        assert_eq!(labels(&e), ["สวัสดี"]); assert!(e.is_bubble_key(&Key::Boundary(Boundary::Space)));
        feed(&mut e, &mut log, " ");
        assert_eq!(log.last().unwrap().1, applied(6, "สวัสดี", Some(Boundary::Space), InputLang::Thai));
        assert_eq!(screen(&log), "สวัสดี ");
        hot(&mut e, &mut log, Hotkey::Undo);
        assert_eq!(screen(&log), "l;ylfu ", "undo restores the word and keeps the space");
    }
    #[test] fn space_over_a_live_row_is_a_boundary_with_tab_only() {
        let Some(mut e) = engine() else { return };
        assert_eq!(e.settings_snapshot().accept, AcceptKeys::Tab);
        let mut log = vec![];
        feed(&mut e, &mut log, "l;ylfu");
        assert_eq!(labels(&e), ["สวัสดี"]); assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)));
        feed(&mut e, &mut log, " ");
        assert!(plain_space(&log.last().unwrap().1));
        assert_eq!(screen(&log), "l;ylfu ");
        assert_eq!(e.bubble[0].kind, BubbleKind::Convert { typed: "l;ylfu".into(), thai: "สวัสดี".into() }, "offered after Space, as before");
    }
    #[test] fn space_over_completions_is_a_boundary() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing); space_accepts(&mut e);
        let mut log = vec![];
        feed(&mut e, &mut log, "hel");
        assert_eq!(labels(&e), ["help", "hello", "helmet"]); assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)));
        feed(&mut e, &mut log, " ");
        assert!(plain_space(&log.last().unwrap().1));
        assert_eq!(screen(&log), "hel ");
    }
    #[test] fn space_applies_the_live_row_only_while_it_is_highlighted() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing); space_accepts(&mut e);
        typ(&mut e, &keys("ภาษ")); assert_eq!(labels(&e), ["ภาษ", "ภาษา", "ภาษี"]);
        e.on_key(Key::SelectNext);
        assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)));
        assert!(plain_space(&e.on_key(Key::Boundary(Boundary::Space))), "a completion is highlighted");
        e.reset(); typ(&mut e, &keys("ภาษ"));
        e.on_key(Key::SelectNext); e.on_key(Key::SelectPrev);
        assert_eq!(e.on_key(Key::Boundary(Boundary::Space)), applied(3, "ภาษ", Some(Boundary::Space), InputLang::Thai));
    }
    #[test] fn space_applies_a_reverse_live_row() {
        let Some(mut e) = engine() else { return };
        space_accepts(&mut e); e.opts.rev_live = 0.5;
        typ_th(&mut e, "าืนไ"); assert_eq!(labels(&e), ["know"]);
        assert_eq!(e.on_key(Key::Boundary(Boundary::Space)), applied(4, "know", Some(Boundary::Space), InputLang::Latin));
        assert!(!e.thai_active(), "the next word is typed on the English layout");
    }
    #[test] fn tab_still_applies_with_space_accept_on() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing); space_accepts(&mut e);
        typ(&mut e, "l;ylfu");
        assert_eq!(tab(&mut e), applied(6, "สวัสดี", None, InputLang::Thai));
        e.reset(); typ(&mut e, "hel"); e.on_key(Key::Tab);
        assert_eq!(e.on_key(Key::Char('2')), applied(0, "lo", None, InputLang::Latin), "Tab held + 2");
        e.on_key(Key::TabUp);
        e.reset(); typ(&mut e, "hel"); e.on_key(Key::Tab);
        assert_eq!(e.on_key(Key::Boundary(Boundary::Space)), applied(0, "p", Some(Boundary::Space), InputLang::Latin), "Space rolled over a held Tab applies any row");
    }
    #[test] fn space_accept_with_auto_convert_converts_once() {
        let Some(mut e) = engine() else { return };
        e.opts.auto_convert = true; e.auto_safe = true; space_accepts(&mut e);
        let mut log = vec![];
        feed(&mut e, &mut log, "l;ylfu ");
        assert_eq!(log.last().unwrap().1, applied(6, "สวัสดี", Some(Boundary::Space), InputLang::Thai));
        assert_eq!(screen(&log), "สวัสดี ");
    }
    #[test] fn completes_the_last_word_of_a_thai_run() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        let mut log: Vec<(Option<char>, Outcome)> = vec![];
        e.set_thai_active(true);
        for c in keys("ฉันชอบภาษ").chars() { log.push((en_to_th(&c.to_string()).chars().next(), e.on_key(Key::Char(c)))); }
        assert_eq!(screen(&log), "ฉันชอบภาษ");
        assert_eq!(labels(&e), ["ภาษา", "ภาษี", "ภาษาไทย"], "labelled with the completed word only");
        assert_eq!(e.bubble[0].kind, BubbleKind::Complete { typed: keys("ฉันชอบภาษ"), insert: "ฉันชอบภาษา".into() });
        log.push((None, tab(&mut e)));
        assert_eq!(log.last().unwrap().1.actions[0], Action::Replace { delete: 0, insert: "า".into(), then: None });
        assert_eq!(screen(&log), "ฉันชอบภาษา");
        // English typed on the Thai layout keeps only its reverse live row
        e.reset(); e.opts.rev_live = 0.5; e.thai_comp = Some(Completer::new([("าืนไก".to_string(), 9.0)]));
        typ_th(&mut e, "าืนไ");
        assert_eq!(labels(&e), ["know"]);
        e.reset(); e.opts.rev_live = 1.1; typ_th(&mut e, "าืนไ");
        assert_eq!(labels(&e), ["าืนไก"], "the same run completes as Thai when it is not read as English");
    }
    #[test] fn completes_english_while_typing_above_the_confidence_gate() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        // while typing, the confidence gate — not the number of keys — decides: `he` is already a clear favourite
        typ(&mut e, "he"); assert_eq!(labels(&e), ["help", "hello", "helmet"], "2 letters, one clear favourite");
        typ(&mut e, "l"); assert_eq!(labels(&e), ["help", "hello", "helmet"]);
        let mut log = vec![]; feed(&mut e, &mut log, "\t");
        assert_eq!(log[0].1.actions, vec![Action::Replace { delete: 0, insert: "p".into(), then: None }, Action::HideBubble, Action::SwitchInput(InputLang::Latin)]);
        e.reset(); e.opts.complete_conf = 0.99;
        let o = typ(&mut e, "hel"); assert!(o.iter().all(|x| bubble_items(x).is_none())); assert!(!e.bubble_visible());
        // a finished word is not a confident prefix of its extensions
        e.reset(); e.opts.complete_conf = 0.4; e.en_comp = Some(Completer::new([("you".to_string(), 100.0), ("your".to_string(), 50.0)]));
        typ(&mut e, "you"); assert!(!e.bubble_visible());
        e.reset(); e.en_comp = Some(Completer::new([("you".to_string(), 10.0), ("your".to_string(), 50.0)]));
        typ(&mut e, "you"); assert_eq!(labels(&e), ["your"]);
    }
    #[test] fn pause_mode_offers_completions_once_after_the_idle_time() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        let o = typ(&mut e, "hel"); assert!(o.iter().all(|x| x.actions.is_empty()));
        assert_eq!(idle(&mut e, COMPLETE_IDLE_DEFAULT_MS - 10), vec![]);
        let o = idle(&mut e, 600);
        assert_eq!(o.len(), 1); assert_eq!(bubble_items(&Outcome { swallow: false, actions: o }).unwrap().iter().map(|b| b.label.as_str()).collect::<Vec<_>>(), ["help", "hello", "helmet"]);
        assert_eq!(e.on_idle(Instant::now() + Duration::from_secs(5)), vec![], "shown once per pause");
        // the next key updates the rows in place; the pause after it has nothing to add
        let o = e.on_key(Key::Char('m')); assert_eq!(o.actions, vec![Action::ShowBubble(vec![complete("helm", "helmet")])]);
        assert_eq!(idle(&mut e, 600), vec![]);
        e.on_key(Key::Backspace); assert_eq!(labels(&e), ["help", "hello", "helmet"]);
        assert_eq!(idle(&mut e, 600), vec![]);
        // a boundary takes them away and offers nothing for the finished word
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert_eq!(o.actions, vec![Action::HideBubble]);
        assert_eq!(e.on_idle(Instant::now() + Duration::from_secs(5)), vec![]);
    }
    #[test] fn a_pause_after_a_space_offers_the_next_word() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        e.set_thai_active(false);
        e.en_comp = Some(Completer::new([("you", 50.0), ("can", 20.0), ("are", 30.0), ("zebra", 90.0)].map(|(w, f)| (w.to_string(), f))));
        e.en_bigrams = Some(Bigrams::new([("you", "can", 9.0), ("you", "are", 5.0)].map(|(p, n, c)| (p.to_string(), n.to_string(), c))));
        typ(&mut e, "You "); e.show(vec![], &mut vec![]);
        idle(&mut e, 600);
        assert_eq!(labels(&e), ["can", "are"], "the pairs after `you`, whatever its case");
        let o = tab(&mut e); assert_eq!(o.actions[0], Action::Replace { delete: 0, insert: "can".into(), then: None });
        // a word the pairs do not know offers nothing, nor one with no clear favourite after it, nor Off
        e.reset(); typ(&mut e, "zebra "); e.show(vec![], &mut vec![]); idle(&mut e, 600); assert!(!e.bubble_visible());
        e.en_bigrams = Some(Bigrams::new(["can", "are", "zebra", "you", "x", "y"].map(|n| ("you".to_string(), n.to_string(), 1.0))));
        e.reset(); typ(&mut e, "you "); e.show(vec![], &mut vec![]); idle(&mut e, 600); assert!(!e.bubble_visible());
        e.en_bigrams = Some(Bigrams::new([("you", "can", 9.0), ("you", "are", 5.0)].map(|(p, n, c)| (p.to_string(), n.to_string(), c))));
        e.reset(); e.opts.complete = CompleteMode::Off; typ(&mut e, "you "); e.show(vec![], &mut vec![]); idle(&mut e, 600); assert!(!e.bubble_visible());
        // nor the setting turned off
        e.reset(); e.opts.complete = CompleteMode::Pause;
        assert!(e.apply_settings(SettingsCmd::SetNextWord(false))); assert!(!e.settings_snapshot().next_word);
        typ(&mut e, "you "); e.show(vec![], &mut vec![]); idle(&mut e, 600); assert!(!e.bubble_visible());
    }
    #[test] fn thumbs_down_puts_a_conversion_last_and_up_puts_it_back() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        e.set_thai_active(false);
        let mut m = WordMemory::default(); for w in ["lets", "lets", "cool", "cool"] { m.learn(Some("ok"), w) } e.words = Arc::new(m);
        typ(&mut e, "ok "); idle(&mut e, 600);
        assert_eq!(labels(&e), ["นา", "cool", "lets"]);
        assert_eq!(e.on_key(Key::Hotkey(Hotkey::Rate(3, false))).actions, vec![], "no option there: nothing");
        e.on_key(Key::Hotkey(Hotkey::Rate(0, false)));
        assert_eq!((labels(&e), e.selected()), (vec!["cool".to_string(), "lets".into(), "นา".into()], 0), "last now; Tab takes cool");
        assert!(e.prefs_dirty && e.offer_last.contains("ok"));
        assert!(e.personal.learned().iter().all(|l| l.word != "ok"), "the personal model is not told: นา stays on offer");
        // from now on: still offered, after the rest, however often it is rated down
        for _ in 0..5 {
            e.reset(); typ(&mut e, "ok ");
            assert_eq!(labels(&e), ["นา"], "alone, it is the one option");
            idle(&mut e, 600);
            assert_eq!(labels(&e), ["cool", "lets", "นา"]);
            e.on_key(Key::Hotkey(Hotkey::Rate(2, false)));
        }
        // up: back in front, now and next time
        e.on_key(Key::Hotkey(Hotkey::Rate(2, true)));
        assert_eq!(labels(&e), ["นา", "cool", "lets"]);
        e.reset(); typ(&mut e, "ok "); idle(&mut e, 600);
        assert_eq!(labels(&e), ["นา", "cool", "lets"]);
        assert!(e.offer_last.is_empty());
    }
    #[test] fn your_own_pairs_lead_the_next_words_and_join_a_layout_flip() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        e.set_thai_active(false);
        e.en_bigrams = Some(Bigrams::new([("ok", "so", 9.0), ("ok", "i", 1.0)].map(|(p, n, c)| (p.to_string(), n.to_string(), c))));
        e.en_comp = Some(Completer::new([("so", 50.0), ("i", 50.0)].map(|(w, f)| (w.to_string(), f))));
        let mine = |pairs: &[(usize, &str)]| { let mut m = WordMemory::default(); for &(n, w) in pairs { for _ in 0..n { m.learn(Some("ok"), w) } } Arc::new(m) };
        e.words = mine(&[(5, "lets"), (3, "done"), (2, "cool"), (1, "then")]);
        typ(&mut e, "ok ");
        assert_eq!(labels(&e), ["นา"], "the layout flip at Space");
        idle(&mut e, 600);
        assert_eq!(labels(&e), ["นา", "lets", "done", "cool"], "yours after it, best first; a word typed once and the corpus's have no room");
        assert_eq!(e.selected(), 0, "Tab still applies the flip");
        assert_eq!(e.on_key(Key::Hotkey(Hotkey::Accept(3))).actions[0], Action::Replace { delete: 0, insert: "cool".into(), then: None });
        // no flip: three next words, the corpus filling after yours
        e.reset(); e.words = mine(&[(2, "cool")]);
        typ(&mut e, "ok "); e.show(vec![], &mut vec![]); idle(&mut e, 600);
        assert_eq!(labels(&e), ["cool", "so"]);
        // learn_words off: the corpus alone
        e.reset(); e.opts.learn_words = false;
        typ(&mut e, "ok "); e.show(vec![], &mut vec![]); idle(&mut e, 600);
        assert_eq!(labels(&e), ["so"]);
    }
    #[test] fn a_pause_after_a_thai_word_offers_the_next_one_without_a_space() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause); e.opts.live = false;
        e.thai_comp = Some(Completer::new([("แซ่บ", 10.0), ("มาก", 50.0), ("ของ", 40.0)].map(|(w, f)| (w.to_string(), f))));
        e.thai_bigrams = Some(Bigrams::new([("แซ่บ", "มาก", 9.0), ("แซ่บ", "ของ", 1.0)].map(|(p, n, c)| (p.to_string(), n.to_string(), c))));
        typ_th(&mut e, "แซ่บ"); idle(&mut e, 600);
        assert_eq!(labels(&e), ["มาก"], "only the clear favourite, labelled with the next word");
        assert_eq!(e.bubble[0].kind, BubbleKind::Complete { typed: keys("แซ่บ"), insert: "แซ่บมาก".into() });
        assert_eq!(tab(&mut e).actions[0], Action::Replace { delete: 0, insert: "มาก".into(), then: None });
        // a run that does not end on a dictionary word offers no next word, nor does the setting turned off
        e.reset(); typ_th(&mut e, "แซ่"); idle(&mut e, 600); assert!(!labels(&e).contains(&"มาก".to_string()));
        e.reset(); e.opts.next_word = false; typ_th(&mut e, "แซ่บ"); idle(&mut e, 600); assert!(!labels(&e).contains(&"มาก".to_string()));
    }
    #[test] fn a_thai_run_after_a_word_the_dictionary_lacks_is_still_completed() {
        let (Some(mut m), Some(mut e)) = (model(), engine()) else { return };
        e.load_completers(&mut m); e.opts.complete = CompleteMode::Pause; e.opts.live = false;
        // a name the dictionary lacks, then the word being typed: its row keeps the name in front of it
        typ_th(&mut e, "ปุ๊กกี้ไปโรงเรี"); idle(&mut e, 600);
        assert_eq!(labels(&e).first().map(String::as_str), Some("โรงเรียน"), "{:?}", labels(&e));
        assert_eq!(e.bubble[0].kind, BubbleKind::Complete { typed: keys("ปุ๊กกี้ไปโรงเรี"), insert: "ปุ๊กกี้ไปโรงเรียน".into() });
        // a typo in the head
        e.reset(); typ_th(&mut e, "ขอบคุนมากสำหรั"); idle(&mut e, 600);
        assert_eq!(labels(&e).first().map(String::as_str), Some("สำหรับ"), "{:?}", labels(&e));
        // English typed on the Thai layout offers no Thai completion, as before
        for w in ["qwerty", "asdfghjk", "zxcvbn"] {
            e.reset(); e.set_thai_active(true); typ(&mut e, w); idle(&mut e, 600);
            assert!(!e.bubble.iter().any(|b| matches!(b.kind, BubbleKind::Complete { .. })), "{w}: {:?}", e.bubble);
        }
    }
    /// Gibberish typed fast (`aswd aswd ...`, no Enter) with the app's sources on, every key followed by a typing pause:
    /// per-key and per-pause cost in 25-word windows, to see whether it grows. `PREDICT=1` starts the predictor too.
    #[test] #[ignore] fn gibberish_cost() {
        let (Some(mut m), Some(mut e)) = (model(), engine()) else { return };
        e.load_completers(&mut m); e.corrector = Some(m.corrector()); e.opts.typo_suggestions = true; e.speller = crate::platform::spell::system();
        e.opts.complete = CompleteMode::Pause; e.set_thai_active(std::env::var_os("THAI").is_some());
        if std::env::var_os("NOSPELL").is_some() { e.speller = None }
        if std::env::var_os("NOTYPO").is_some() { e.corrector = None }
        if std::env::var_os("NOSLIPS").is_some() { e.opts.slips = None }
        if std::env::var_os("NOCOMPLETE").is_some() { e.opts.complete = CompleteMode::Off }
        if std::env::var_os("PREDICT").is_some() {
            let dir = std::env::temp_dir().join(format!("tt-gib-{}", std::process::id())); let _ = std::fs::remove_dir_all(&dir);
            let oracle = Arc::new(typethai_core::predict::KnownWords::new(Arc::clone(&e.det.th_dict), Arc::clone(&e.det.en_words)));
            e.predict = Some(crate::predict::Predict::spawn(dir, oracle));
        }
        let word = std::env::var("WORD").unwrap_or_else(|_| "aswd".into());
        let (mut keys_us, mut idle_us, mut sp_us, mut worst) = (0f64, 0f64, 0f64, (0f64, String::new()));
        for wi in 1..=300 {
            for c in word.chars().chain([' ']) {
                let k = if c == ' ' { Key::Boundary(Boundary::Space) } else { Key::Char(c) };
                let t = Instant::now(); std::hint::black_box(e.on_key(k)); let d = t.elapsed().as_secs_f64() * 1e6;
                if c == ' ' { sp_us += d } else { keys_us += d }
                if d > worst.0 { worst = (d, format!("key {c:?} word {wi}")) }
                let t = Instant::now(); std::hint::black_box(e.on_idle(Instant::now() + Duration::from_millis(60))); let d = t.elapsed().as_secs_f64() * 1e6;
                idle_us += d; if d > worst.0 { worst = (d, format!("idle after {c:?} word {wi}")) }
            }
            if wi % 25 == 0 {
                let n = word.chars().count() as f64 * 25.0;
                println!("words {:>3}: key {:>8.1} us  space {:>8.1} us  pause {:>8.1} us  (line {} words, worst {:.1} ms at {})", wi, keys_us / n, sp_us / 25.0, idle_us / (n + 25.0), e.line.len(), worst.0 / 1e3, worst.1);
                (keys_us, idle_us, sp_us, worst) = (0.0, 0.0, 0.0, (0.0, String::new()));
            }
        }
    }
    /// The system spell checker alone: each call's cost on gibberish, then calls fired faster than it answers (a
    /// burst of typing) to see whether waits pile up.
    #[test] #[ignore] fn speller_cost() {
        let Some(sp) = crate::platform::spell::system() else { return };
        for w in ["aswd", "asdfgh", "qwerty", "zxcvbn", "sdfsdf", "helo", "the", "jjjj"] {
            let t = Instant::now(); let g = sp.guesses("", w).map_or(0, |g| g.len()); let a = t.elapsed().as_secs_f64() * 1e3;
            let t = Instant::now(); let c = sp.completions("i want ", w).len(); let b = t.elapsed().as_secs_f64() * 1e3;
            println!("{w:>8}: guesses {g} in {a:.1} ms, completions {c} in {b:.1} ms");
        }
        let words = ["asw", "aswd", "qwe", "qwer", "zxc", "zxcv", "sdf", "sdfs"];
        let t0 = Instant::now(); let mut waits = vec![];
        for i in 0..80 { let t = Instant::now(); let w = words[i % words.len()]; if i % 5 == 4 { sp.guesses("", w); } else { sp.completions("", w); } waits.push(t.elapsed().as_secs_f64() * 1e3); }
        let total = t0.elapsed().as_secs_f64() * 1e3; waits.sort_by(f64::total_cmp);
        println!("burst of 80: {total:.0} ms, wait p50 {:.1} p90 {:.1} max {:.1} ms", waits[40], waits[72], waits[79]);
    }
    fn complete(typed: &str, insert: &str) -> BubbleItem { BubbleItem { label: insert.into(), kind: BubbleKind::Complete { typed: typed.into(), insert: insert.into() } } }
    /// One English letter is enough: after the pause the frequency list ranks `h` to its top words, and Tab applies the
    /// whole word to the single typed letter.
    #[test] fn one_english_letter_is_enough_for_a_completion() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        typ(&mut e, "h");
        assert_eq!(labels(&e), Vec::<String>::new(), "nothing while the keys are still coming");
        let o = idle(&mut e, 600);
        let items = bubble_items(&Outcome { swallow: false, actions: o }).cloned().unwrap_or_default();
        assert_eq!(items, vec![complete("h", "help"), complete("h", "hello"), complete("h", "helmet")], "{:?}", labels(&e));
        tab(&mut e);
        assert_eq!(e.buffer(), "", "the row was applied and the word is the one it inserted");
    }
    /// Thai asks from one key too, after a pause; while typing it still waits for three keys.
    #[test] fn one_thai_key_is_enough_after_a_pause() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        e.opts.live = false;
        typ_th(&mut e, "ภ");
        let o = idle(&mut e, 600);
        assert!(bubble_items(&Outcome { swallow: false, actions: o }).is_some_and(|v| v.iter().any(|b| b.label == "ภาษา")), "{:?}", labels(&e));
        // while typing, the same word needs three keys: two are not enough, the third offers it
        let Some(mut t) = engine() else { return };
        completers(&mut t, CompleteMode::Typing);
        t.opts.live = false;
        typ_th(&mut t, "ภา");
        assert_eq!(labels(&t), Vec::<String>::new(), "two keys while typing");
        typ_th(&mut t, "ษ");
        assert!(labels(&t).iter().any(|l| l == "ภาษา"), "{:?}", labels(&t));
    }
    // ---------- the contextual predictor ----------
    /// An engine with the words the test needs and no model at all: only the predictor's path is exercised, so it does
    /// not need `TYPETHAI_MODEL`.
    fn bare_engine(th_dict: &[&str], en_words: &[&str]) -> Engine {
        // the classifier's own feature counts: 29 for a token, those plus 9 context features for the second stage
        let lr = |n: usize| typethai_core::classifier::Lr { w: vec![0.0; n], b: 0.0, mu: vec![0.0; n], sd: vec![1.0; n] };
        let flip = typethai_core::classifier::FlipModel { stage1: lr(29), stage2: lr(38), threshold: 0.0, names: vec![] };
        let det = Detector {
            thai: typethai_core::ngram::Ngram::default(), english: typethai_core::ngram::Ngram::default(),
            th_dict: Arc::new(typethai_core::dict::Dict::new(th_dict.iter().map(|w| w.to_string()))),
            en_words: Arc::new(en_words.iter().map(|w| w.to_string()).collect()),
            brands: Default::default(), collapse: false, params: typethai_core::detector::Params::default(),
        };
        Engine::new(det, PersonalModel::new(flip, None, DEFAULT_PERSONAL), None, Options { tab_key: TabKey::Accept, ..Options::default() })
    }
    /// The predictor's thread over a fresh state directory, trusting `known` as real words (the host passes its own
    /// dictionaries; the model itself only ever learns what this user typed).
    fn predictor(e: &mut Engine, tag: &str, known: &[&str]) {
        let dir = std::env::temp_dir().join(format!("typethai-predict-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let words: std::collections::HashSet<String> = known.iter().map(|w| w.to_string()).collect();
        let oracle = Arc::new(typethai_core::predict::KnownWords::new(Arc::new(typethai_core::dict::Dict::new(words.iter().cloned())), Arc::new(words)));
        e.predict = Some(crate::predict::Predict::spawn(dir, oracle));
    }
    /// Wait for the predictor's thread to have taken the line in: the model learns on that thread, so a test that asks
    /// before the learning lands is a race, not a failure.
    fn learned(e: &mut Engine) { if let Some(p) = &e.predict { p.flush() } }
    /// Tick the idle timer until `done`: the model answers from its own thread, so the row arrives a tick later.
    /// The budget is generous: the model trains on that thread and a loaded machine (the whole suite at once, a CI
    /// runner) can take seconds, which is not the test being wrong.
    fn until_idle(e: &mut Engine, done: impl Fn(&Engine) -> bool) -> bool {
        for _ in 0..600 {
            e.on_idle(Instant::now() + Duration::from_millis(600));
            if done(e) { return true }
            std::thread::sleep(Duration::from_millis(5));
        }
        done(e)
    }
    /// A word the app always offers back as its English (`ok` -> นา) gets that row after the pause too — first, with the
    /// Thai completions under it — and Tab applies the English.
    #[test] fn the_always_offered_english_joins_the_pause_rows() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        e.thai_comp = Some(Completer::new([("นาน".to_string(), 9.0), ("นาง".to_string(), 5.0)]));
        typ_th(&mut e, "นา");
        assert_eq!(e.buffer(), "ok", "the keys typed for นา");
        idle(&mut e, 600);
        assert_eq!(labels(&e), ["ok", "นาน", "นาง"], "the English first, the Thai words under it");
        assert_eq!(replaced(&[tab(&mut e)]), ["ok"], "Tab applies the English row");
        assert_eq!(e.buffer(), "", "and the word is the one it inserted");
    }
    #[test] fn the_predictor_finishes_a_word_from_the_line_before_it() {
        let mut e = bare_engine(&[], &[]);
        // the frequency list cannot extend "pars"; only the model can
        e.en_comp = Some(Completer::new([("helmet".to_string(), 9.0)]));
        e.opts.complete = CompleteMode::Pause; e.opts.slips = None;
        predictor(&mut e, "line", &["please", "refactor", "the", "parser"]);
        // the line the user finished is what the model learns from
        typ(&mut e, "please refactor the parser\n");
        learned(&mut e);
        typ(&mut e, "pars");
        assert!(until_idle(&mut e, |e| labels(e).iter().any(|l| l == "parser")), "no predicted row: {:?}", labels(&e));
    }
    #[test] fn an_accepted_prediction_is_edited_as_the_word() {
        let mut e = bare_engine(&[], &[]);
        e.en_comp = Some(Completer::new([("helmet".to_string(), 9.0)]));
        e.opts.complete = CompleteMode::Typing; e.opts.slips = None;
        predictor(&mut e, "accept", &["please", "refactor", "the", "parser"]);
        typ(&mut e, "please refactor the parser\n");
        learned(&mut e);
        typ(&mut e, "pars");
        assert!(until_idle(&mut e, |e| labels(e).iter().any(|l| l == "parser")), "no predicted row: {:?}", labels(&e));
        // the row carries the whole word as its insert, and Tab applies it exactly like a completion: what the keys
        // typed stays on screen and the rest goes after it
        assert!(e.bubble.iter().any(|b| matches!(&b.kind, BubbleKind::Complete { typed, insert } if typed == "pars" && insert == "parser")), "{:?}", labels(&e));
        let o = tab(&mut e);
        assert!(o.actions.iter().any(|a| matches!(a, Action::Replace { delete: 0, insert, .. } if insert.as_str() == "er")), "{:?}", o.actions);
    }
    #[test] fn a_thai_prediction_keeps_the_run_in_front_of_its_word() {
        let mut e = bare_engine(&["สวัสดี", "ครับ"], &[]);
        e.thai_comp = Some(Completer::new([("สวัสดี".to_string(), 9.0), ("ครับ".to_string(), 9.0)]));
        e.opts.complete = CompleteMode::Pause; e.opts.slips = None; e.opts.live = false;
        predictor(&mut e, "thai", &["สวัสดี", "ครับ"]);
        typ_th(&mut e, "สวัสดีครับ");
        typ(&mut e, "\n");
        // the second visit: the run's last word is what the model finishes, and the row keeps the head in front of it
        e.set_thai_active(true);
        typ(&mut e, &keys("สวัสดีครั"));
        assert!(until_idle(&mut e, |e| e.bubble.iter().any(|b| matches!(&b.kind, BubbleKind::Complete { insert, .. } if insert == "สวัสดีครับ"))), "{:?}", labels(&e));
    }
    #[test] fn the_predictor_is_off_without_its_setting() {
        let mut e = bare_engine(&[], &[]);
        e.en_comp = Some(Completer::new([("helmet".to_string(), 9.0)]));
        e.opts.complete = CompleteMode::Pause; e.opts.slips = None;
        predictor(&mut e, "off", &["please", "refactor", "the", "parser"]);
        typ(&mut e, "please refactor the parser\n");
        e.opts.predict = false;
        typ(&mut e, "pars");
        // the model may still answer; the setting keeps every row off the bubble
        for _ in 0..40 { e.on_idle(Instant::now() + Duration::from_millis(600)); std::thread::sleep(Duration::from_millis(5)); }
        assert_eq!(labels(&e), Vec::<String>::new(), "a row with the setting off");
    }
    /// What one predicted word costs the predictor's thread, on a model bootstrapped from this build's word lists:
    /// `cargo test --release -p typethai-desktop predict_cost -- --ignored --nocapture`.
    #[test] #[ignore] fn predict_cost() {
        let Some(mut m) = model() else { return };
        let dir = std::env::temp_dir().join(format!("typethai-predict-cost-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let words: Vec<String> = m.english_freq.keys().cloned().collect();
        let oracle = Arc::new(typethai_core::predict::KnownWords::new(
            Arc::new(typethai_core::dict::Dict::new(m.thai_words.iter().cloned())),
            Arc::new(words.iter().cloned().collect())));
        let config = typethai_predict::Config { state_dir: dir.clone(), oracle: Some(oracle), show_threshold: None };
        use typethai_predict::Predictor as _;
        let mut ngram = typethai_predict::ngram::NgramPredictor::open(&config, typethai_predict::Params::default()).expect("open");
        // 5,000 lines of 8 words: a heavy typist's history
        let lines: Vec<String> = (0..5000).map(|i| (0..8).map(|j| words[(i * 8 + j * 7919) % words.len()].clone()).collect::<Vec<_>>().join(" ")).collect();
        let t = Instant::now();
        let mut observes: Vec<u128> = lines.iter().map(|l| { let t = Instant::now(); ngram.observe(l); t.elapsed().as_nanos() }).collect();
        let boot = t.elapsed().as_secs_f64();
        observes.sort_unstable();
        let heap = ngram.heap_bytes();
        let before = "the quick brown fox jumps over the lazy dog and then ";
        for len in [1usize, 2, 4] {
            let prefixes: Vec<String> = words.iter().filter(|w| w.len() > len + 2).take(64).map(|w| w[..len].to_string()).collect();
            let mut ns: Vec<u128> = vec![];
            for p in &prefixes {
                for _ in 0..200 {
                    let t = Instant::now();
                    std::hint::black_box(ngram.complete(&typethai_predict::Query { before, prefix: p }));
                    ns.push(t.elapsed().as_nanos());
                }
            }
            ns.sort_unstable();
            println!("complete {len}-letter prefix: p50 {:.1} us p99 {:.1} us (n={})", ns[ns.len() / 2] as f64 / 1e3, ns[ns.len() * 99 / 100] as f64 / 1e3, ns.len());
        }
        println!("observe: p50 {:.0} us p99 {:.0} us; 5,000 lines bootstrapped in {boot:.2} s; heap {} MiB", observes[observes.len() / 2] as f64 / 1e3, observes[observes.len() * 99 / 100] as f64 / 1e3, heap / (1024 * 1024));
        let t = Instant::now(); ngram.persist().expect("persist"); let write = t.elapsed().as_secs_f64() * 1e3;
        let size = std::fs::metadata(dir.join(typethai_predict::ngram::SNAPSHOT_FILE)).map_or(0, |m| m.len());
        let t = Instant::now();
        let _ = typethai_predict::ngram::NgramPredictor::open(&config, typethai_predict::Params::default()).expect("restore");
        println!("snapshot: {} KB, persist {write:.0} ms, restore {:.0} ms", size / 1024, t.elapsed().as_secs_f64() * 1e3);
        let _ = std::fs::remove_dir_all(&dir);
        // what the query, the adapter and the projection add to a keystroke on the key thread (the model answers on its
        // own thread, so this is the whole cost the user can feel)
        let Some(mut e) = engine() else { return };
        e.load_completers(&mut m);
        let run = keys("วันนี้ฉันอยากไปกินข้าวที่ร้านอาห");
        for on in [false, true] {
            e.predict = None;
            if on { predictor(&mut e, "keystroke", &[]) }
            e.opts.complete = CompleteMode::Typing; e.opts.predict = on;
            let mut ns: Vec<u128> = vec![];
            for _ in 0..50 { e.reset(); e.set_thai_active(true); for c in run.chars() { let t = Instant::now(); std::hint::black_box(e.on_key(Key::Char(c))); ns.push(t.elapsed().as_nanos()) } }
            ns.sort_unstable();
            println!("on_key over a 30-char Thai run, predictor {on}: p50 {:.1} us p99 {:.1} us (n={})", ns[ns.len() / 2] as f64 / 1e3, ns[ns.len() * 99 / 100] as f64 / 1e3, ns.len());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join(format!("typethai-predict-{}-keystroke", std::process::id())));
    }
    #[test] fn the_preview_shows_when_focus_lands_in_a_text_field() {
        let Some(mut e) = engine() else { return };
        assert_eq!(e.on_focus(true), vec![Action::Badge(true)]);
        assert_eq!(e.on_focus(true), vec![], "one show while it is up");
        assert_eq!(e.on_focus(false), vec![Action::Badge(false)]);
        assert_eq!(e.on_focus(false), vec![], "already down");
        e.opts.input_badge = false;
        assert_eq!(e.on_focus(true), vec![], "setting off");
        assert_eq!(e.on_focus(false), vec![]);
    }
    #[test] fn a_key_takes_the_preview_down_and_a_long_pause_brings_it_back() {
        let Some(mut e) = engine() else { return };
        e.on_focus(true);
        let t = Instant::now();
        assert_eq!(e.on_keystroke(t), vec![Action::Badge(false)]);
        assert_eq!(e.on_keystroke(t), vec![], "already down");
        let idle = e.opts.badge_idle.expect("the default pause");
        assert_eq!(e.on_idle(t + idle - Duration::from_millis(10)), vec![], "not yet");
        assert_eq!(e.on_idle(t + idle), vec![Action::Badge(true)]);
        assert_eq!(e.on_idle(t + idle * 2), vec![], "up once per pause");
        assert_eq!(e.on_keystroke(t + idle * 2), vec![Action::Badge(false)], "typing again");
        assert_eq!(e.on_idle(t + idle * 4), vec![Action::Badge(true)], "and back after the next pause");
    }
    #[test] fn the_model_offers_the_next_word_where_the_pairs_have_nothing() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        predictor(&mut e, "next-word", &["zorble", "quux"]);
        // a line the user finished: the model learns it when the line ends
        typ(&mut e, "zorble quux"); e.on_key(Key::Boundary(Boundary::Enter));
        learned(&mut e);
        // then its word follows "zorble ", where the built-in pairs know nothing
        typ(&mut e, "zorble ");
        let got = until_idle(&mut e, |e| labels(e).iter().any(|l| l == "quux"));
        assert!(got, "the model's word: {:?}", labels(&e));
        // and it keeps the pairs' rows when they have any (they lead, the model's word is the last one)
        assert!(labels(&e).len() <= 3);
        // with the model off, only the pairs would be left: none for a word they do not know
        e.opts.predict = false;
        e.on_key(Key::Boundary(Boundary::Space));
        assert!(until_idle(&mut e, |e| !e.bubble_visible()));
        assert_eq!(labels(&e), Vec::<String>::new());
    }
    #[test] fn off_keeps_the_preview_to_the_focus_that_showed_it() {
        let Some(mut e) = engine() else { return };
        assert!(e.apply_settings(SettingsCmd::SetBadgeIdle(None)), "Off");
        assert_eq!(e.settings_snapshot().badge_idle, None);
        assert_eq!(e.on_focus(true), vec![Action::Badge(true)], "focus still shows it");
        let t = Instant::now();
        e.on_keystroke(t);
        assert_eq!(e.on_idle(t + Duration::from_secs(600)), vec![], "and a pause never brings it back");
        assert_eq!(e.on_focus(true), vec![Action::Badge(true)], "a new focus does");
    }
    #[test] fn the_preview_follows_its_pause_setting() {
        let Some(mut e) = engine() else { return };
        let five = Some(Duration::from_millis(5000));
        assert!(e.apply_settings(SettingsCmd::SetBadgeIdle(five)));
        assert!(!e.apply_settings(SettingsCmd::SetBadgeIdle(five)), "same delay is not a change");
        assert_eq!(e.settings_snapshot().badge_idle, five);
        e.on_focus(true);
        let t = Instant::now();
        e.on_keystroke(t);
        assert_eq!(e.on_idle(t + Duration::from_millis(2000)), vec![], "the default would have shown it");
        assert_eq!(e.on_idle(t + Duration::from_millis(5000)), vec![Action::Badge(true)]);
    }
    #[test] fn no_preview_outside_a_text_field_or_while_paused() {
        let Some(mut e) = engine() else { return };
        let t = Instant::now();
        assert_eq!(e.on_keystroke(t), vec![], "outside a text field there is nothing to take down");
        assert_eq!(e.on_idle(t + e.opts.badge_idle.expect("the default pause") * 2), vec![], "and none to bring back");
        e.paused = true;
        assert_eq!(e.on_focus(true), vec![], "paused: no preview");
        assert_eq!(e.on_idle(t + e.opts.badge_idle.expect("the default pause") * 2), vec![]);
        e.paused = false;
        assert_eq!(e.on_focus(true), vec![Action::Badge(true)], "and it is not lost: focus is still there");
    }
    #[test] fn a_look_after_a_key_leaves_the_preview_down() {
        let Some(mut e) = engine() else { return };
        e.on_focus(true);
        assert_eq!(e.set_field(false), vec![Action::Badge(false)], "focus moved off a text field: it goes");
        assert!(e.badge_shown() == false);
        assert_eq!(e.set_field(true), vec![], "a text field, but the user just typed: nothing on the spot");
        assert!(!e.badge_shown());
        let t = Instant::now();
        e.on_keystroke(t);
        assert_eq!(e.on_idle(t + e.opts.badge_idle.expect("the default pause")), vec![Action::Badge(true)], "and the pause after it shows it");
    }
    #[test] fn a_pause_takes_the_preview_down_and_the_setting_too() {
        let Some(mut e) = engine() else { return };
        e.on_focus(true);
        let o = e.on_key(Key::Hotkey(Hotkey::TogglePause));
        assert!(o.actions.contains(&Action::Badge(false)), "pausing takes it down");
        assert!(!e.on_key(Key::Hotkey(Hotkey::TogglePause)).actions.contains(&Action::Badge(true)), "unpausing does not show one by itself");
        e.on_focus(true);
        assert!(e.apply_settings(SettingsCmd::SetInputBadge(false)));
        assert_eq!(e.hide_badge(), vec![Action::Badge(false)], "the setting going off takes it down");
        assert_eq!(e.hide_badge(), vec![], "already down");
    }
    #[test] fn the_bubble_has_the_window_and_the_preview_returns_when_it_goes() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        e.on_focus(true);
        let t = Instant::now();
        e.on_keystroke(t);
        typ(&mut e, "hel"); idle(&mut e, 600); assert_eq!(labels(&e), ["help", "hello", "helmet"], "the bubble is up");
        assert_eq!(e.on_idle(t + e.opts.badge_idle.expect("the default pause") * 2), vec![], "no preview over the bubble");
        let o = e.on_key(Key::Esc); assert_eq!(o.actions, vec![Action::HideBubble]);
        assert_eq!(e.on_idle(t + e.opts.badge_idle.expect("the default pause") * 3), vec![Action::Badge(true)], "the bubble is gone");
    }
    #[test] fn focus_leaving_the_field_takes_the_bubble_down() {
        // a click elsewhere, an app switch or a window closing that no key went with: the look at focus that follows
        // finds no text field, and the rail must not stay up over the field the user has gone from
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        e.on_focus(true);
        typ(&mut e, "hel"); idle(&mut e, 600); assert!(e.bubble_visible());
        assert_eq!(e.on_focus(false), vec![Action::HideBubble]);
        assert!(!e.bubble_visible() && e.buffer().is_empty(), "a fresh state, as for a click");
        assert_eq!(e.on_idle(Instant::now() + Duration::from_secs(5)), vec![], "and nothing comes back on its own");
        assert_eq!(e.on_focus(false), vec![], "already down");
    }
    #[test] fn a_look_after_a_key_takes_the_bubble_down_off_a_text_field() {
        // Enter sends a chat message and the app moves focus off the box: the look armed by the key finds no field
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        e.on_focus(true);
        typ(&mut e, "hel"); idle(&mut e, 600); assert!(e.bubble_visible());
        assert_eq!(e.set_field(true), vec![], "still in the field: the rows stay");
        assert!(e.bubble_visible());
        assert_eq!(e.set_field(false), vec![Action::HideBubble]);
        assert!(!e.bubble_visible());
    }
    #[test] fn focus_leaving_takes_the_bubble_and_the_preview_down_together() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        e.on_focus(true);
        typ(&mut e, "hel"); idle(&mut e, 600); assert!(e.bubble_visible());
        e.badge_up = true; // the preview is up as well (it came back over the field at some point)
        assert_eq!(e.on_focus(false), vec![Action::HideBubble, Action::Badge(false)]);
    }
    #[test] fn keys_the_hook_never_saw_take_the_bubble_down() {
        // a loaded machine: the app in front answers Accessibility slowly, the key hook overruns and macOS switches it
        // off for a moment (kCGEventTapDisabledByTimeout). The Enter typed meanwhile went straight to the app, so the
        // rows are about text that is no longer being typed: when the hook comes back, nothing of them stays up
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        e.on_focus(true);
        typ(&mut e, "hel"); idle(&mut e, 600); assert!(e.bubble_visible());
        e.badge_up = true;
        // (Enter, typed here, never reached the engine)
        assert_eq!(e.keys_missed(), vec![Action::HideBubble, Action::Badge(false)]);
        assert!(!e.bubble_visible() && e.buffer().is_empty(), "a fresh state");
        assert_eq!(e.on_idle(Instant::now() + Duration::from_secs(5)), vec![], "and nothing comes back on its own");
        typ(&mut e, "x"); assert_eq!(e.buffer(), "x", "the next word is not glued onto the keys before the gap");
        assert_eq!(e.keys_missed(), vec![], "nothing up: nothing to take down");
    }
    #[test] fn focus_leaving_takes_a_held_tab_indicator_down() {
        let Some(mut e) = engine() else { return };
        e.on_focus(true);
        typ(&mut e, "hel");
        let t = Instant::now();
        assert!(e.on_key(Key::Tab).swallow, "held back in case R follows");
        e.tab_at = Some(t);
        assert!(e.on_idle(t + TAB_CHORD_MIN).iter().any(|a| matches!(a, Action::Hold(Some(_)))));
        assert_eq!(e.on_focus(false).first(), Some(&Action::Hold(None)));
    }
    #[test] fn a_key_with_pause_rows_up_updates_them_in_place() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        typ(&mut e, "hel"); idle(&mut e, 600); assert_eq!(labels(&e), ["help", "hello", "helmet"]);
        assert_eq!(e.on_key(Key::Char('m')), Outcome { swallow: false, actions: vec![Action::ShowBubble(vec![complete("helm", "helmet")])] }, "one update, no hide");
        assert_eq!(e.on_key(Key::Char('e')), Outcome { swallow: false, actions: vec![Action::ShowBubble(vec![complete("helme", "helmet")])] });
        assert_eq!(e.on_key(Key::Char('x')), Outcome { swallow: false, actions: vec![Action::HideBubble] }, "nothing left for helmex");
        assert_eq!(idle(&mut e, 600), vec![]);
        assert_eq!(e.on_key(Key::Char('q')), Outcome::pass(), "no rows up: the next key waits for the pause again");
    }
    /// Eight equally likely extensions: the best one is an eighth of the offer, under the 0.15 completion floor.
    fn weak_completer() -> Completer {
        Completer::new(["held", "helm", "helmet", "helper", "helps", "help", "hello", "helms"].map(|w| (w.to_string(), 10.0)))
    }
    #[test] fn a_weak_pause_completion_offer_is_kept_off_the_bubble() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        e.en_comp = Some(weak_completer());
        typ(&mut e, "hel");
        assert_eq!(idle(&mut e, 600), vec![], "the gate emptied the offer on an empty bubble");
        assert!(!e.bubble_visible());
        assert_eq!(e.rank.pending(), 1, "the suppressed offer is recorded, not silently dropped");
    }
    #[test] fn a_strong_pause_completion_offer_is_kept() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        typ(&mut e, "hel");
        idle(&mut e, 600);
        assert_eq!(labels(&e), ["help", "hello", "helmet"], "one word is two thirds of the offer");
        assert_eq!(e.rank.pending(), 0, "a shown offer stands until it closes");
    }
    #[test] fn the_gate_keeps_a_row_with_no_floor() {
        let Some(mut e) = engine() else { return };
        let convert = BubbleItem { label: "สวัสดี".into(), kind: BubbleKind::Convert { typed: "l;ylfu".into(), thai: "สวัสดี".into() } };
        let mut a = vec![];
        e.show_candidates(vec![Candidate::bare(convert.clone(), Src::Convert)], &mut a);
        assert_eq!(a, vec![Action::ShowBubble(vec![convert])]);
    }
    #[test] fn indices_address_the_rows_left_after_the_gate() {
        let Some(mut e) = engine() else { return };
        let complete = |label: &str, conf: f64| Candidate::scored(BubbleItem { label: label.into(), kind: BubbleKind::Complete { typed: "hel".into(), insert: label.into() } }, Src::Completion, conf);
        let convert = BubbleItem { label: "สวัสดี".into(), kind: BubbleKind::Convert { typed: "l;ylfu".into(), thai: "สวัสดี".into() } };
        e.word = "hel".into();
        let mut a = vec![];
        e.show_candidates(vec![complete("help", 0.6), complete("helmet", 0.1), Candidate::bare(convert, Src::Convert)], &mut a);
        assert_eq!(labels(&e), ["สวัสดี", "help"], "the weak completion is gone, the rest keep display order");
        assert_eq!(e.shown.iter().map(|c| c.item.clone()).collect::<Vec<_>>(), e.bubble, "shown is the bubble, score for score");
        assert_eq!(e.on_key(Key::Hotkey(Hotkey::Accept(2))), Outcome::pass(), "no row at the old index");
        assert!(e.bubble_visible());
        let o = e.on_key(Key::Hotkey(Hotkey::Accept(1)));
        assert_eq!(o.actions[0], Action::Replace { delete: 0, insert: "p".into(), then: None }, "row 1 is help");
        assert!(!e.bubble_visible());
    }
    #[test] fn a_key_keeps_the_wrong_layout_thai_rows_under_the_live_row() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        typ(&mut e, &keys("ภาษ")); assert_eq!(labels(&e), ["ภาษ"]);
        idle(&mut e, 600); assert_eq!(labels(&e), ["ภาษ", "ภาษา", "ภาษี"]);
        let o = e.on_key(Key::Char(keys("า").chars().next().unwrap()));
        assert!(matches!(o.actions.as_slice(), [Action::ShowBubble(_)]), "{:?}", o.actions);
        assert_eq!(labels(&e), ["ภาษา", "ภาษาไทย"], "the live row follows the word and the rows stay under it");
    }
    /// Counts the spell checker's completion calls.
    struct CountingSpeller(Arc<std::sync::atomic::AtomicUsize>);
    impl Speller for CountingSpeller {
        fn guesses(&self, _: &str, _: &str) -> Option<Vec<String>> { None }
        fn completions(&self, _: &str, p: &str) -> Vec<String> { self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst); if p.starts_with("hel") { vec!["helium".into()] } else { vec![] } }
    }
    #[test] fn a_key_keeps_spell_checker_rows_that_still_fit_without_calling_it() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        e.en_comp = Some(Completer::new([("help".to_string(), 30.0)])); e.speller = Some(Box::new(CountingSpeller(calls.clone())));
        typ(&mut e, "hel"); idle(&mut e, 600); assert_eq!(labels(&e), ["helium", "help"]);
        let before = calls.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(e.on_key(Key::Char('i')).actions, vec![Action::ShowBubble(vec![BubbleItem { label: "helium".into(), kind: BubbleKind::Complete { typed: "heli".into(), insert: "helium".into() } }])]);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), before, "no spell checker on a key");
        idle(&mut e, 600); assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), before + 1, "the pause tops up");
        assert_eq!(labels(&e), ["helium"]);
    }
    #[test] fn pause_mode_waits_for_the_configured_delay() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        assert!(e.apply_settings(SettingsCmd::SetCompleteIdle(Duration::from_millis(150))));
        assert!(!e.apply_settings(SettingsCmd::SetCompleteIdle(Duration::from_millis(150))), "same delay is not a change");
        assert_eq!(e.settings_snapshot().complete_idle, Duration::from_millis(150));
        typ(&mut e, "hel");
        assert_eq!(idle(&mut e, 149), vec![], "just before the delay");
        assert_eq!(idle(&mut e, 150).len(), 1, "at the delay");
        assert_eq!(labels(&e), ["help", "hello", "helmet"]);
        e.apply_settings(SettingsCmd::SetCompleteIdle(Duration::from_millis(600)));
        e.reset(); typ(&mut e, "hel");
        assert_eq!(idle(&mut e, 599), vec![], "a longer delay waits longer");
        assert_eq!(idle(&mut e, 600).len(), 1);
    }
    #[test] fn an_accepted_completion_is_edited_as_the_word() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        typ(&mut e, "hel"); tab(&mut e);
        e.on_key(Key::Backspace); assert_eq!(e.buffer(), "hel");
        assert_eq!(labels(&e), ["help", "hello", "helmet"]);
        e.reset(); typ(&mut e, "hel"); tab(&mut e); typ(&mut e, "er");
        assert_eq!(e.buffer(), "helper");
        e.reset(); typ(&mut e, "hel"); tab(&mut e); e.on_key(Key::Boundary(Boundary::Space));
        e.on_key(Key::Backspace); e.on_key(Key::Backspace); assert_eq!(e.buffer(), "hel");
        e.reset(); e.set_thai_active(true); typ_th(&mut e, "ภาษ"); tab(&mut e);
        e.on_key(Key::Backspace); assert_eq!(e.buffer(), keys("ภาษ"));
        assert_eq!(labels(&e), ["ภาษา", "ภาษี", "ภาษาไทย"]);
        tab(&mut e); typ_th(&mut e, "ไทย"); assert_eq!(e.buffer(), keys("ภาษาไทย"));
    }
    struct FixingSpeller;
    impl Speller for FixingSpeller { fn guesses(&self, _: &str, w: &str) -> Option<Vec<String>> { matches!(w, "ths" | "thiss").then(|| vec!["this".into()]) } }
    #[test] fn a_typo_row_retypes_only_what_differs() {
        let Some(mut e) = engine_typo() else { return };
        e.opts.auto_convert = true; e.auto_safe = true; e.opts.auto_level = AutoLevel::Eager;
        let mut log = vec![]; feed(&mut e, &mut log, "l;ylf ");
        assert_eq!(labels(&e), ["l;ylf", "สวัสดี", "สวัสดิ", "วัด"]);
        hot(&mut e, &mut log, Hotkey::Accept(1));
        assert_eq!(log.last().unwrap().1, applied(1, "ี ", None, InputLang::Thai), "only the space goes; ด stays");
        assert_eq!(screen(&log), "สวัสดี ");
        e.reset(); e.opts.auto_convert = false; e.speller = Some(Box::new(FixingSpeller));
        let mut log = vec![]; feed(&mut e, &mut log, "ths ");
        assert_eq!(labels(&e), ["this"]);
        hot(&mut e, &mut log, Hotkey::Accept(0));
        assert_eq!(log.last().unwrap().1, applied(2, "is ", None, InputLang::Latin));
        assert_eq!(screen(&log), "this ");
    }
    #[test] fn a_fix_that_changes_only_spacing_keeps_the_layout() {
        let Some(mut e) = engine_typo() else { return };
        e.speller = Some(Box::new(FixingSpeller));
        let mut log = vec![]; feed(&mut e, &mut log, "thiss ");
        hot(&mut e, &mut log, Hotkey::Accept(0));
        assert_eq!(log.last().unwrap().1, Outcome { swallow: true, actions: vec![Action::Replace { delete: 2, insert: " ".into(), then: None }, Action::HideBubble] }, "no input source switch");
        assert_eq!(screen(&log), "this ");
    }
    #[test] fn a_completion_in_a_terminal_keeps_the_text_before_the_word() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        e.delete_unit = DeleteUnit::Grapheme;
        let mut log = vec![]; feed(&mut e, &mut log, "ok ");
        e.set_thai_active(true);
        for c in keys("ฉันชอบภาษ").chars() { log.push((en_to_th(&c.to_string()).chars().next(), e.on_key(Key::Char(c)))); }
        log.push((None, tab(&mut e)));
        assert_eq!(log.last().unwrap().1.actions[0], Action::Replace { delete: 0, insert: "า".into(), then: None });
        assert_eq!(screen_in(DeleteUnit::Grapheme, &log), "ok ฉันชอบภาษา");
    }
    #[test] fn undo_counts_backspaces_in_the_apps_unit() {
        for (unit, n) in [(DeleteUnit::CodePoint, 6), (DeleteUnit::Grapheme, 4)] {
            let Some(mut e) = engine() else { return };
            e.delete_unit = unit;
            let mut log = vec![]; feed(&mut e, &mut log, "l;ylfu\t");
            assert_eq!(log.last().unwrap().1.actions[0], Action::Replace { delete: 6, insert: "สวัสดี".into(), then: None });
            hot(&mut e, &mut log, Hotkey::Undo);
            assert_eq!(log.last().unwrap().1.actions[0], Action::Replace { delete: n, insert: "l;ylfu".into(), then: None }, "{unit:?}: ส|วั|ส|ดี");
            assert_eq!(screen_in(unit, &log), "l;ylfu");
        }
    }
    #[test] fn a_reverse_conversion_counts_backspaces_in_the_apps_unit() {
        for (unit, n) in [(DeleteUnit::CodePoint, 4), (DeleteUnit::Grapheme, 3)] {
            let Some(mut e) = engine() else { return };
            e.delete_unit = unit; e.opts.rev_live = 0.5;
            e.set_thai_active(true);
            let mut log = vec![];
            for c in keys("าืนไ").chars() { log.push((en_to_th(&c.to_string()).chars().next(), e.on_key(Key::Char(c)))); }
            assert_eq!(labels(&e), ["know"]);
            log.push((None, tab(&mut e)));
            assert_eq!(log.last().unwrap().1.actions[0], Action::Replace { delete: n, insert: "know".into(), then: None }, "{unit:?}: าื|น|ไ");
            assert_eq!(screen_in(unit, &log), "know");
        }
    }
    struct CompletingSpeller;
    impl Speller for CompletingSpeller {
        fn guesses(&self, _: &str, _: &str) -> Option<Vec<String>> { None }
        fn completions(&self, _: &str, p: &str) -> Vec<String> { if p == "hel" { vec!["helium".into()] } else { vec![] } }
    }
    #[test] fn the_spell_checker_tops_up_only_after_a_pause() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        e.en_comp = Some(Completer::new([("help".to_string(), 30.0)])); e.speller = Some(Box::new(CompletingSpeller));
        typ(&mut e, "hel"); assert_eq!(labels(&e), ["help"], "no spell checker on a keystroke");
        e.reset(); e.opts.complete = CompleteMode::Pause;
        typ(&mut e, "hel"); idle(&mut e, 600); assert_eq!(labels(&e), ["helium", "help"], "its best word leads");
    }
    /// Completes `hel` to `helpless` and fixes `ths`, and keeps the line it was given in front of each word.
    struct ContextSpeller(Arc<std::sync::Mutex<Vec<String>>>);
    impl Speller for ContextSpeller {
        fn guesses(&self, before: &str, w: &str) -> Option<Vec<String>> { self.0.lock().unwrap().push(before.into()); (w == "ths").then(|| vec!["this".into()]) }
        fn completions(&self, before: &str, p: &str) -> Vec<String> { self.0.lock().unwrap().push(before.into()); if p == "hel" { vec!["helpless".into(), "helper".into()] } else { vec![] } }
    }
    #[test] fn the_spell_checker_reads_the_line_in_front_of_the_word() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause); e.opts.live = false;
        let seen = Arc::new(std::sync::Mutex::new(vec![]));
        e.speller = Some(Box::new(ContextSpeller(seen.clone())));
        typ(&mut e, "can you hel"); idle(&mut e, 600);
        assert_eq!(seen.lock().unwrap().last().unwrap(), "can you ");
        e.on_key(Key::Boundary(Boundary::Space)); typ(&mut e, "ths ");
        assert_eq!(seen.lock().unwrap().last().unwrap(), "can you hel ", "a finished word's guesses");
        e.on_key(Key::Boundary(Boundary::Enter)); typ(&mut e, "hel"); idle(&mut e, 600);
        assert_eq!(seen.lock().unwrap().last().unwrap(), "", "a new line starts over");
    }
    #[test] fn a_key_keeps_the_spell_checkers_row_first() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        e.en_comp = Some(Completer::new([("help".to_string(), 30.0), ("helper".to_string(), 20.0), ("helpful".to_string(), 10.0)]));
        e.speller = Some(Box::new(ContextSpeller(Arc::default())));
        typ(&mut e, "hel"); idle(&mut e, 600); assert_eq!(labels(&e), ["helpless", "help", "helper"]);
        typ(&mut e, "p"); assert_eq!(labels(&e), ["helpless", "helper", "helpful"], "the model's rows follow the new prefix");
        typ(&mut e, "l"); assert_eq!(labels(&e), ["helpless"]);
    }
    #[test] fn esc_mutes_completions_until_the_word_ends() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        typ(&mut e, "hel"); idle(&mut e, 600); assert!(e.bubble_visible());
        let o = e.on_key(Key::Esc); assert!(o.swallow); assert_eq!(o.actions, vec![Action::HideBubble]);
        typ(&mut e, "m"); assert_eq!(idle(&mut e, 600), vec![]); assert!(!e.bubble_visible());
        typ(&mut e, "x hel"); idle(&mut e, 600);
        assert_eq!(labels(&e), ["help", "hello", "helmet"]);
    }
    #[test] fn off_mode_never_completes() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Off);
        typ(&mut e, "hel"); assert_eq!(idle(&mut e, 600), vec![]); assert!(!e.bubble_visible());
        e.reset(); typ(&mut e, &keys("ภาษ")); idle(&mut e, 600);
        assert_eq!(labels(&e), ["ภาษ"], "only the live conversion");
        completers(&mut e, CompleteMode::Typing); e.reset(); typ(&mut e, &keys("ภาษ"));
        assert_eq!(labels(&e), ["ภาษ", "ภาษา", "ภาษี"], "same engine, completions on");
    }
    #[test] fn finished_words_rank_first() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        typ(&mut e, "hel"); assert_eq!(labels(&e), ["help", "hello", "helmet"]);
        e.reset(); typ(&mut e, "helmet helmet helmet hel");
        assert_eq!(labels(&e), ["helmet", "help", "hello"]);
    }
    #[test] fn a_new_word_is_offered_after_three_finishes() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        typ(&mut e, "helix helix hel"); assert_eq!(labels(&e), ["help", "hello", "helmet"]);
        e.reset(); typ(&mut e, "helix hel"); assert_eq!(labels(&e), ["helix", "help", "hello"]);
    }
    #[test] fn an_accepted_completion_is_learned() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        for _ in 0..3 {
            typ(&mut e, "hel");
            let i = labels(&e).iter().position(|l| l == "helmet").expect("helmet offered");
            e.on_key(Key::Hotkey(Hotkey::Accept(i))); typ(&mut e, " ");
        }
        typ(&mut e, "x hel"); assert_eq!(labels(&e), ["helmet", "help", "hello"]);
    }
    #[test] fn learns_letters_only_words_without_their_punctuation() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        typ(&mut e, "helium9 helium9 helium9 hel"); assert_eq!(labels(&e), ["help", "hello", "helmet"]);
        e.reset(); typ(&mut e, "(Helium), helium. helium! hel"); assert_eq!(labels(&e), ["helium", "help", "hello"]);
        e.reset(); e.never.insert("helmet".into());
        typ(&mut e, "helmet helmet helmet hel"); assert_eq!(labels(&e), ["helium", "help", "hello"], "blocked words are not learned");
    }
    #[test] fn a_converted_word_is_learned_as_its_result() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        typ_th(&mut e, "ภาษ"); assert_eq!(labels(&e), ["ภาษา", "ภาษี", "ภาษาไทย"]);
        e.reset(); e.set_thai_active(false);
        typ(&mut e, &format!("{} ", keys("ภาษี"))); e.on_key(Key::Hotkey(Hotkey::ForceConvert)); typ(&mut e, "a");
        e.reset(); typ_th(&mut e, "ภาษ"); assert_eq!(labels(&e), ["ภาษี", "ภาษา", "ภาษาไทย"]);
    }
    #[test] fn learning_off_neither_learns_nor_ranks_by_memory() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        assert!(e.apply_settings(SettingsCmd::SetLearnWords(false)));
        assert!(!e.apply_settings(SettingsCmd::SetLearnWords(false)), "same value is not a change");
        typ(&mut e, "helmet helmet helmet hel"); assert_eq!(labels(&e), ["help", "hello", "helmet"]);
        e.apply_settings(SettingsCmd::SetLearnWords(true));
        e.reset(); typ(&mut e, "hel"); assert_eq!(labels(&e), ["help", "hello", "helmet"], "nothing was learned while off");
        e.reset(); typ(&mut e, "helmet helmet helmet hel"); assert_eq!(labels(&e), ["helmet", "help", "hello"]);
        e.apply_settings(SettingsCmd::SetLearnWords(false));
        e.reset(); typ(&mut e, "hel"); assert_eq!(labels(&e), ["help", "hello", "helmet"], "what was learned is not used while off");
        assert!(!e.settings_snapshot().learn_words);
    }
    #[test] fn forget_clears_learned_words() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        typ(&mut e, "helmet helmet helmet hel"); assert_eq!(labels(&e), ["helmet", "help", "hello"]);
        let saves = e.events_since_save;
        assert_eq!(e.settings_snapshot().words_learned, 1);
        assert!(e.apply_settings(SettingsCmd::ForgetWords));
        assert_eq!(e.settings_snapshot().words_learned, 0);
        assert_eq!(e.events_since_save, saves + 1, "a forget is saved");
        e.reset(); typ(&mut e, "hel"); assert_eq!(labels(&e), ["help", "hello", "helmet"]);
    }
    #[test] fn the_previous_word_ranks_completions() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Typing);
        e.opts.learn_words = false;
        let pairs = |v: &[(&str, &str)]| Some(Bigrams::new(v.iter().map(|(p, n)| (p.to_string(), n.to_string(), 5.0))));
        e.en_bigrams = pairs(&[("my", "helmet")]);
        e.thai_bigrams = pairs(&[("ชอบ", "ภาษี")]);
        typ(&mut e, "my hel"); assert_eq!(labels(&e), ["helmet", "help", "hello"]);
        e.reset(); typ(&mut e, "my\nhel"); assert_eq!(labels(&e), ["help", "hello", "helmet"], "not across a line break");
        e.reset(); typ(&mut e, "hel"); assert_eq!(labels(&e), ["help", "hello", "helmet"]);
        // Thai: the dictionary word before the tail inside the run, else the word before the run
        e.reset(); typ_th(&mut e, "ภาษ"); assert_eq!(labels(&e), ["ภาษา", "ภาษี", "ภาษาไทย"]);
        e.reset(); typ_th(&mut e, "ฉันชอบภาษ"); assert_eq!(labels(&e), ["ภาษี", "ภาษา", "ภาษาไทย"]);
        e.reset(); typ_th(&mut e, "ชอบ ภาษ"); assert_eq!(labels(&e), ["ภาษี", "ภาษา", "ภาษาไทย"]);
        e.reset(); typ_th(&mut e, "ชอบมากภาษ"); assert_eq!(labels(&e), ["ภาษา", "ภาษี", "ภาษาไทย"]);
    }
    /// `cargo test --release -p typethai-desktop completion_cost -- --ignored --nocapture`: per-keystroke cost of the
    /// Typing-mode rows on the real model, and each prefix's top word and confidence.
    #[test] #[ignore] fn completion_cost() {
        let (Some(mut m), Some(mut e)) = (model(), engine()) else { return };
        e.opts.complete = CompleteMode::Typing; e.load_completers(&mut m); e.speller = crate::platform::spell::system();
        let (th, en) = (m.thai_completer(), m.english_completer());
        for p in ["hel", "wor", "tha", "pro", "com", "beca", "thi", "sta", "goo", "abo"] { let c = en.complete(p, 1, Context::default()); println!("en {p}\t{:?}\t{:.2}", c.words, c.confidence) }
        for p in ["ภาษ", "สวั", "ขอบ", "ประ", "ความ", "โรงเ", "มหา", "คอม", "อร่", "ทำง"] { let c = th.complete(p, 1, Context::default()); println!("th {p}\t{:?}\t{:.2}", c.words, c.confidence) }
        let run = keys("วันนี้ฉันอยากไปกินข้าวที่ร้านอาห");
        let cases: [(&str, bool, String); 8] = [("en hel", false, "hel".into()), ("en the hel", false, "the hel".into()), ("en becau", false, "becau".into()), ("en a candel", false, "a candel".into()),
            ("en the tje", false, "the tje".into()), ("wrong-layout ภาษ", false, keys("ภาษ")), ("thai slip สวัสก", true, keys("สวัสก")), ("thai run 30", true, run.clone())];
        let measure = |e: &mut Engine| {
            for (name, thai, k) in &cases {
                e.reset(); e.set_thai_active(*thai); typ(e, k);
                let up = e.completions_up();
                for ask in [Ask::Typing, Ask::Refresh] {
                    let mut ns: Vec<u128> = (0..2000).map(|_| { let t = Instant::now(); std::hint::black_box(e.completion_rows(ask, &up)); t.elapsed().as_nanos() }).collect();
                    ns.sort_unstable();
                    println!("{name} {ask:?}: rows {:?} p50 {:.1} us p99 {:.1} us", labels(e), ns[1000] as f64 / 1e3, ns[1980] as f64 / 1e3);
                }
            }
            // whole keystrokes (live row included) over the 30-char run on the English layout, with and without completion;
            // Pause: each key comes with the rows of a pause up, the in-place refresh
            for (mode, thai) in [(CompleteMode::Off, false), (CompleteMode::Typing, false), (CompleteMode::Pause, false), (CompleteMode::Off, true), (CompleteMode::Typing, true), (CompleteMode::Pause, true)] {
                e.opts.complete = mode;
                let mut ns: Vec<u128> = vec![];
                for _ in 0..50 { e.reset(); e.set_thai_active(thai); for c in run.chars() {
                    if mode == CompleteMode::Pause && e.completions_up().is_empty() && !e.buffer().is_empty() { e.on_idle(Instant::now() + Duration::from_secs(1)); }
                    let t = Instant::now(); std::hint::black_box(e.on_key(Key::Char(c))); ns.push(t.elapsed().as_nanos())
                } }
                ns.sort_unstable();
                println!("on_key {mode:?} {}: p50 {:.1} us p99 {:.1} us (n={})", if thai { "thai layout" } else { "en layout" }, ns[ns.len() / 2] as f64 / 1e3, ns[ns.len() * 99 / 100] as f64 / 1e3, ns.len());
            }
        };
        // Ctrl+Opt+R over the longest selection the local rows read: spell checker and corrector, on the key thread
        e.corrector = Some(m.corrector());
        for (name, text) in [("en", "teh quick brwon fox jumsp ovre the lazy dog "), ("th", "เมื่อวานฉันไปตลาดกับแม่ ")] {
            let text: String = text.repeat(20).chars().take(SELECTION_LOCAL_MAX).collect();
            let t = Instant::now(); let rows = e.selection_rows(&text);
            println!("selection {name} {} chars: {} rows in {:.1} ms", text.chars().count(), rows.len(), t.elapsed().as_secs_f64() * 1e3);
        }
        for w in ["teh", "the", "brwon", "quick"] {
            let t = Instant::now(); let g = e.speller.as_ref().and_then(|s| s.guesses("", w)).map_or(0, |g| g.len());
            println!("spell checker guesses({w}): {g} in {:.2} ms", t.elapsed().as_secs_f64() * 1e3);
        }
        e.corrector = None;
        println!("-- no context");
        measure(&mut e);
        // worst case for the context path: a memory at its caps, and 20k corpus followers after the previous word
        let (mut en_words, mut th_words): (Vec<&String>, Vec<&String>) = (m.english_freq.keys().collect(), m.thai_words.iter().collect());
        en_words.sort(); th_words.sort();
        for (i, w) in en_words.iter().take(2500).chain(th_words.iter().take(2500)).enumerate() {
            for j in 0..2 { Arc::make_mut(&mut e.words).learn(Some(["the", "ที่"][(i + j) % 2]), w) }
        }
        let followers = |prev: &str, ws: &[&String]| Bigrams::new(ws.iter().take(20_000).enumerate().map(|(i, w)| (prev.to_string(), w.to_string(), 1.0 + i as f64 % 97.0)));
        (e.en_bigrams, e.thai_bigrams) = (Some(followers("the", &en_words)), Some(followers("ที่", &th_words)));
        println!("-- memory of {} words, followers: the {} ที่ {}", e.words.len(), e.en_bigrams.as_ref().unwrap().followers("the").len(), e.thai_bigrams.as_ref().unwrap().followers("ที่").len());
        let t = Instant::now(); let json = e.words.to_json();
        println!("words.json: {} KB, to_json {:.2} ms", json.len() / 1024, t.elapsed().as_secs_f64() * 1e3);
        e.opts.complete = CompleteMode::Typing;
        measure(&mut e);
    }
    /// Flags `candel` with the guesses the macOS checker gives, in its order.
    struct CandelSpeller;
    impl Speller for CandelSpeller { fn guesses(&self, _: &str, w: &str) -> Option<Vec<String>> { (w == "candel").then(|| ["cancel", "candle", "Handel"].map(String::from).to_vec()) } }
    #[test] fn a_slipped_key_still_reaches_the_word_meant() {
        let (Some(mut m), Some(mut e)) = (model(), engine_typo()) else { return };
        e.opts.complete = CompleteMode::Pause; e.load_completers(&mut m); e.speller = Some(Box::new(CandelSpeller));
        typ(&mut e, "candel"); idle(&mut e, 600);
        assert!(!e.bubble_visible(), "the slipped reading is 0.085 of the offer, under the completion floor");
        // the slip machinery itself, with the trigger out of the way
        e.opts.floors.completion = 0.0;
        e.reset(); typ(&mut e, "candel"); idle(&mut e, 600);
        assert_eq!(labels(&e), ["candles", "candle", "cancel"], "candle is el swapped; mid-word the word may go on");
        e.opts.slips = None;
        e.reset(); typ(&mut e, "candel"); assert_eq!(idle(&mut e, 600), vec![], "read as typed, no word starts with candel");
        e.opts.slips = Some(Slips::default());
        e.reset(); typ(&mut e, "light a candel "); assert_eq!(labels(&e), ["candle", "cancel", "Handel"]);
        e.reset(); typ(&mut e, "we must candel "); assert_eq!(labels(&e), ["cancel", "candle", "Handel"], "the previous word decides");
        // Thai on the Thai layout, completed mid-word; Thai typed on the English layout, fixed under its conversion
        e.reset(); e.set_thai_active(true); typ(&mut e, &keys("สวัสก")); idle(&mut e, 600);
        assert_eq!(labels(&e), ["สวัสดี", "สวัสดิ์", "สวัสดิภาพ"], "ก is next to ด");
        e.reset(); e.set_thai_active(false); typ(&mut e, &format!("{} ", keys("โรงเรยีน")));
        assert_eq!(labels(&e), ["โรงเรยีน", "โรงเรียน", "โรงเรือน"], "ยี swapped");
        e.reset(); typ(&mut e, &format!("{} ", keys("ร้านอาหร"))); assert_eq!(labels(&e), ["ร้านอาหร", "ร้านอาหาร"], "า left out");
    }
    #[test] fn the_rank_log_keeps_the_rows_offered_and_the_row_applied() {
        let Some(mut e) = engine_typo() else { return };
        e.opts.pick_ctrl = true;
        // a typo of the word just finished: the corrector's fixes, in its order
        typ(&mut e, &format!("{} ", keys("โรงเรยีน")));
        let rows = e.bubble.len();
        assert!(rows >= 2, "more than one row to choose between");
        e.on_key(Key::PickRow(1));
        let offers = e.rank.take_pending();
        assert_eq!(offers.len(), 1, "one offer, one line");
        assert_eq!((offers[0].rows.len(), offers[0].w.as_str()), (rows, keys("โรงเรยีน").as_str()));
        let pick = offers[0].pick.clone().expect("a row was applied");
        assert_eq!((pick.i, pick.how), (1, How::Digit), "the second row, picked with a number");
    }
    #[test] fn one_word_is_one_offer_however_many_keys_refresh_it() {
        let Some(mut e) = engine() else { return };
        typ(&mut e, "l;ylfu");
        assert!(e.bubble_visible(), "the live row came up while the word was still being typed");
        e.on_key(Key::Esc);
        assert_eq!(e.rank.take_pending().len(), 1, "five keystrokes, one word: one line");
    }
    #[test] fn a_dismissed_bubble_is_logged_with_no_pick() {
        let Some(mut e) = engine_typo() else { return };
        typ(&mut e, &format!("{} ", keys("โรงเรยีน")));
        assert!(!e.bubble.is_empty());
        e.on_key(Key::Esc);
        let offers = e.rank.take_pending();
        assert_eq!((offers.len(), offers[0].pick.clone()), (1, None), "nothing was applied, and that is the measurement");
    }
    #[test] fn nothing_is_logged_while_learn_from_my_typing_is_off() {
        let Some(mut e) = engine_typo() else { return };
        e.opts.learn_words = false;
        typ(&mut e, &format!("{} ", keys("โรงเรยีน")));
        assert!(!e.bubble.is_empty(), "the bubble still offers it");
        e.on_key(Key::Hotkey(Hotkey::Accept(0)));
        assert!(e.rank.is_empty(), "the log goes with the setting");
    }
    #[test] fn resetting_learning_clears_the_rank_log() {
        let Some(mut e) = engine_typo() else { return };
        typ(&mut e, &format!("{} ", keys("โรงเรยีน")));
        e.on_key(Key::Hotkey(Hotkey::Accept(0)));
        assert_eq!(e.rank.pending(), 1);
        assert!(e.apply_settings(SettingsCmd::ResetLearning));
        assert_eq!((e.rank.pending(), e.rank.cleared, e.rank.is_empty()), (0, true, true), "and the file goes with it");
    }
    #[test] fn model_completers_skip_english_without_its_frequencies() {
        let Some(mut m) = model() else { return };
        let Some(mut e) = engine() else { return };
        e.opts.complete = CompleteMode::Pause;
        e.load_completers(&mut m);
        typ(&mut e, &keys("ภาษ")); idle(&mut e, 600);
        assert_eq!(labels(&e), ["ภาษ", "ภาษา", "ภาษี"]);
        e.reset(); typ(&mut e, "hel"); idle(&mut e, 600);
        if !m.english_freq.is_empty() { assert_eq!(labels(&e), ["help", "hello", "hell"]); }
        m.english_freq.clear(); e.load_completers(&mut m);
        e.reset(); typ(&mut e, "hel"); assert_eq!(idle(&mut e, 600), vec![], "no English frequencies: no English completion");
        e.reset(); typ(&mut e, &keys("ภาษ")); idle(&mut e, 600);
        assert_eq!(labels(&e), ["ภาษ", "ภาษา", "ภาษี"], "Thai still completes");
    }
    #[test] fn english_on_the_thai_layout_below_the_live_bar_is_offered_after_a_pause() {
        let Some(mut e) = engine() else { return };
        completers(&mut e, CompleteMode::Pause);
        e.thai_comp = Some(Completer::new([("ฟิวเจอร์".to_string(), 9.0), ("ฟิต".to_string(), 5.0)]));
        e.en_comp = Some(Completer::new([("stab".to_string(), 3.0), ("stable".to_string(), 9.0)]));
        typ_th(&mut e, "หะฟิ");
        assert!(!e.bubble_visible(), "stab scores under the live bar while typing");
        idle(&mut e, 600);
        assert_eq!(labels(&e), ["stab"], "the English word, not ฟิวเจอร์");
        assert_eq!(replaced(&[tab(&mut e)]), ["stab"]);
        e.reset(); typ_th(&mut e, "หะฟิ ");
        assert_eq!(labels(&e), ["stab"], "offered after Space too");
        e.reset(); typ_th(&mut e, "ฟิ"); idle(&mut e, 600);
        assert_eq!(labels(&e), ["ฟิวเจอร์", "ฟิต"], "Thai still completes");
        e.reset(); e.en_comp = Some(Completer::new([("stable".to_string(), 9.0)]));
        typ_th(&mut e, "หะฟิ"); idle(&mut e, 600);
        assert!(!labels(&e).contains(&"stab".to_string()), "only words the English list knows");
    }

    // ---------- English real-word rows (confusion sets: `form` -> `from`), one word late ----------
    /// Toy English pairs where `from` beats `form` between `letter` and `the`, and a margin of 1 nat.
    fn real_words(e: &mut Engine) {
        use typethai_core::confusion::{Confusions, RealWords, Scorer};
        let bg = Bigrams::new([("a", "letter", 20.0), ("letter", "form", 1.0), ("letter", "from", 40.0), ("from", "the", 500.0), ("form", "the", 5.0), ("the", "form", 30.0), ("the", "bank", 50.0)]);
        let freq: std::collections::HashMap<String, f64> = [("a", 90000.0), ("form", 100.0), ("from", 3000.0), ("the", 50000.0), ("letter", 200.0), ("bank", 300.0)].into_iter().map(|(w, f)| (w.to_string(), f)).collect();
        e.real_words = Some(RealWords::with(Confusions::tinyfix(), Scorer::new(&freq, 10.0), 1.0, &[]));
        e.en_bigrams = Some(bg); e.opts.live = false;
    }
    fn real_row(e: &Engine) -> Option<(usize, String, String)> {
        e.bubble.iter().find_map(|b| match &b.kind { BubbleKind::RealWord { back, typed, word } => Some((*back, typed.clone(), word.clone())), _ => None })
    }
    #[test] fn a_real_word_row_comes_one_word_late_and_tab_applies_it() {
        let Some(mut e) = engine() else { return };
        real_words(&mut e);
        let mut log = vec![];
        feed(&mut e, &mut log, "a letter form ");
        assert_eq!(real_row(&e), None, "the next word is not known yet");
        feed(&mut e, &mut log, "the ");
        assert_eq!(real_row(&e), Some((1, "form".into(), "from".into())));
        assert_eq!(e.bubble[0].reason(), Some(Reason::Typo), "a typo-style row (red mark)");
        assert_eq!(screen(&log), "a letter form the ", "offering it changed nothing");
        feed(&mut e, &mut log, "\t");
        assert_eq!(screen(&log), "a letter from the ");
        assert!(!e.bubble_visible());
        hot(&mut e, &mut log, Hotkey::Undo);
        assert_eq!(screen(&log), "a letter form the ", "Undo puts the typed word back");
        // typing on takes the row away: it is never applied to the next word
        e.reset(); let mut log = vec![];
        feed(&mut e, &mut log, "a letter form the b");
        assert!(!e.bubble_visible());
        feed(&mut e, &mut log, "\t");
        assert!(screen(&log).starts_with("a letter form the b"), "{:?}", screen(&log));
    }
    #[test] fn space_never_applies_a_real_word_row() {
        let Some(mut e) = engine_default() else { return };
        real_words(&mut e);
        let mut log = vec![];
        feed(&mut e, &mut log, "a letter form the ");
        assert!(real_row(&e).is_some());
        assert!(!e.space_applies(), "the word is finished: Space is a plain space");
        assert!(!e.is_bubble_key(&Key::Boundary(Boundary::Space)));
        let o = e.on_key(Key::Boundary(Boundary::Space)); assert!(plain_space(&o)); log.push((Some(' '), o));
        assert_eq!(screen(&log), "a letter form the  ");
        // a Tab tap highlights it, and Space then applies it without typing a space
        e.reset(); let mut log = vec![];
        feed(&mut e, &mut log, "a letter form the ");
        let o = tab(&mut e); assert!(first_replace(&o).is_none()); log.push((None, o));
        feed(&mut e, &mut log, " ");
        assert_eq!(screen(&log), "a letter from the ");
    }
    #[test] fn ctrl_alt_digits_and_shift_arrows_reach_a_real_word_row() {
        let Some(mut e) = engine_default() else { return };
        real_words(&mut e);
        let mut log = vec![];
        feed(&mut e, &mut log, "a letter form the ");
        let o = e.on_key(Key::SelectNext); assert!(o.swallow); assert_eq!(o.actions, vec![Action::Select(0)]);
        let o = e.on_key(Key::SelectPrev); assert!(o.swallow);
        log.push((None, e.on_key(Key::Hotkey(Hotkey::Accept(0)))));
        assert_eq!(screen(&log), "a letter from the ");
    }
    #[test] fn auto_convert_never_applies_a_real_word_row() {
        let Some(mut e) = engine_default() else { return };
        real_words(&mut e);
        e.opts.auto_convert = true; e.auto_safe = true; e.opts.auto_level = AutoLevel::default();
        let o = typ(&mut e, "a letter form the bank ");
        assert!(untouched(&o), "no key, no change");
        e.reset(); let o = typ(&mut e, "a letter form the ");
        assert!(untouched(&o)); assert!(real_row(&e).is_some(), "still only offered");
    }
    #[test] fn real_word_rows_skip_names_and_follow_punctuation() {
        let Some(mut e) = engine() else { return };
        real_words(&mut e);
        // a capital mid-sentence is a name; at the start of the line it is a word
        typ(&mut e, "a letter Form the "); assert_eq!(real_row(&e), None);
        e.reset(); typ(&mut e, "letter FORM the "); assert_eq!(real_row(&e), None, "capitals are left alone");
        // punctuation ends the run: the word before it is checked on its left alone, with the punctuation kept
        e.reset(); let mut log = vec![];
        feed(&mut e, &mut log, "a letter form, ");
        assert_eq!(real_row(&e), Some((0, "form,".into(), "from,".into())));
        feed(&mut e, &mut log, "\t");
        assert_eq!(screen(&log), "a letter from, ");
        // a compound or a digit after the word is not punctuation
        e.reset(); typ(&mut e, "a letter form-based "); assert_eq!(real_row(&e), None);
        e.reset(); typ(&mut e, "a letter form2 "); assert_eq!(real_row(&e), None);
        // Backspace into the word after an applied fix: it is the buffer again, the fix stays on screen
        e.reset(); let mut log = vec![];
        feed(&mut e, &mut log, "a letter form the \t");
        log.push((Some('\u{8}'), e.on_key(Key::Backspace)));
        assert_eq!(e.buffer(), "the"); assert_eq!(screen(&log), "a letter from the");
        // punctuation between two words: no next word for the first
        e.reset(); typ(&mut e, "a letter form. the "); assert_eq!(real_row(&e), None);
        // Enter and Tab boundaries offer none
        e.reset(); typ(&mut e, "a letter form the\n"); assert!(!e.bubble_visible());
        // off with the typo switch
        e.reset(); e.opts.typo_suggestions = false; typ(&mut e, "a letter form the "); assert_eq!(real_row(&e), None);
    }
    #[test] fn a_spelling_row_for_the_new_word_wins_over_a_real_word_row() {
        let Some(mut e) = engine() else { return };
        real_words(&mut e); e.speller = Some(Box::new(FakeSpeller));
        typ(&mut e, "a letter form ths ");
        assert_eq!(real_row(&e), None); assert_eq!(labels(&e)[0], "this");
    }
    #[test] fn the_shipped_model_offers_real_word_rows() {
        let Some(mut m) = model() else { return };
        let Some(mut e) = engine() else { return };
        e.load_completers(&mut m);
        if e.real_words.is_none() { eprintln!("SKIP: no English pairs in this model"); return }
        e.opts.live = false;
        typ(&mut e, "i got a letter form the ");
        assert_eq!(real_row(&e).map(|r| r.2), Some("from".into()));
        let rows = |o: &[Outcome]| o.iter().filter_map(bubble_items).flatten().filter(|b| matches!(b.kind, BubbleKind::RealWord { .. })).count();
        for clean in ["i think that is the best way to go home ", "we were there for two days and it was too hot ", "they said they would come here later than us "] {
            e.reset(); let o = typ(&mut e, clean); assert_eq!(rows(&o), 0, "{clean}");
        }
    }

    // ---------- Tab cycle (`TabKey::Cycle`, docs/tab-cycle.md) ----------
    type Log = Vec<(Option<char>, Outcome)>;
    /// Tab cycle on, with the `completers` words: `hel` offers help / hello / helmet.
    /// Words kept are not learned, so the rows keep their order from one case to the next.
    fn tab_cycle(e: &mut Engine) { completers(e, CompleteMode::Typing); e.opts.tab_key = TabKey::Cycle; e.opts.learn_words = false; }
    /// `k` pressed in the field: logged with the char the app types when the key passes (in the active layout), and the
    /// input source followed the way the platform follows it.
    fn press(e: &mut Engine, log: &mut Log, k: Key) -> Outcome {
        let typed = match &k {
            Key::Char(c) => Some(if e.thai_active() { en_to_th(&c.to_string()).chars().next().unwrap() } else { *c }),
            Key::Boundary(b) => b.text().chars().next(), Key::Backspace => Some('\u{8}'), _ => None,
        };
        let o = e.on_key(k);
        for a in &o.actions { if let Action::SwitchInput(l) = a { e.set_thai_active(*l == InputLang::Thai) } }
        log.push((typed, o.clone())); o
    }
    fn press_str(e: &mut Engine, log: &mut Log, s: &str) { for c in s.chars() { press(e, log, key_of(c)); } }
    /// A Tab tap (down and up).
    fn tap(e: &mut Engine, log: &mut Log) -> Outcome { let mut o = press(e, log, Key::Tab); o.actions.extend(press(e, log, Key::TabUp).actions); o }
    fn switches(o: &Outcome) -> Vec<InputLang> { o.actions.iter().filter_map(|a| if let Action::SwitchInput(l) = a { Some(*l) } else { None }).collect() }
    fn cycle_shown(o: &Outcome) -> Option<Option<(usize, usize)>> { o.actions.iter().rev().find_map(|a| if let Action::Cycle(c) = a { Some(*c) } else { None }) }
    fn edits(o: &Outcome) -> usize { o.actions.iter().filter(|a| matches!(a, Action::Replace { .. })).count() }

    #[cfg(target_os = "macos")]
    #[test]
    fn early_tab_uses_the_frame_at_commit() {
        // A 50 ms pause and an 8 ms positioning delay. Sweep the frame
        // relative to a 12 ms tap, including a rolled letter before release.
        let mut counts = [[0; 4]; 3];
        for (i, down) in [65, 90, 120].into_iter().enumerate() {
            for drawn in [60, 72, 78, 84, 93, 150] {
                for mode in [TabKey::Cycle, TabKey::Accept] {
                    for rolled in [false, true] {
                        for thai in [false, true] {
                            let mut e = bare_engine(&[], &[]);
                            completers(&mut e, CompleteMode::Pause);
                            e.opts.tab_key = mode;
                            e.opts.live = false;
                            e.set_thai_active(thai);
                            let mut log = vec![];
                            let (prefix, completed, suffix) = if thai { ("ภาษ", "ภาษา", "ห") } else { ("hel", "help", "s") };
                            press_str(&mut e, &mut log, &if thai { keys(prefix) } else { prefix.into() });
                            e.on_idle(e.pause_deadline().unwrap());
                            assert_eq!(labels(&e)[0], completed);
                            let letter = Key::Char('s');
                            let commit = down + if rolled { 9 } else { 12 };
                            let mut route = |key, at, typed| {
                                let o = e.on_mac_key(key, at >= drawn);
                                log.push((typed, o));
                            };
                            route(Key::Tab, down, Some('\t'));
                            if rolled { route(letter.clone(), commit, suffix.chars().next()); }
                            route(Key::TabUp, down + 12, None);
                            if !rolled { route(letter, down + 15, suffix.chars().next()); }
                            let actual = screen(&log);
                            let want = if drawn <= commit { format!("{completed}{suffix}") } else { format!("{prefix}\t{suffix}") };
                            counts[i][match (drawn <= commit, actual == want) {
                                (true, true) => 0, (true, false) => 1,
                                (false, true) => 2, (false, false) => 3,
                            }] += 1;
                        }
                    }
                }
            }
        }
        // [accepted, missed, literal, wrong fallback] for each down time.
        assert_eq!(counts, [[16, 0, 32, 0], [40, 0, 8, 0], [40, 0, 8, 0]]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn early_tab_cannot_cross_a_replacement_or_dismissal() {
        let mut e = bare_engine(&[], &[]);
        completers(&mut e, CompleteMode::Pause);
        for dismiss in [true, false] {
            e.reset();
            typ(&mut e, "hel");
            idle(&mut e, 60);
            assert_eq!(e.on_mac_key(Key::Tab, false), SWALLOWED);
            if dismiss {
                e.on_mac_key(Key::Esc, false);
            } else {
                e.show(vec![complete("hel", "hello")], &mut vec![]);
            }
            assert_eq!(e.on_mac_key(Key::TabUp, true), SWALLOWED);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn early_tab_preserves_repeats_hold_and_chords() {
        let mut e = bare_engine(&[], &[]);
        tab_cycle(&mut e);
        e.opts.live = false;
        assert_eq!(e.on_mac_key(Key::Tab, false), SWALLOWED);
        assert!(types_only_a_tab(&e.on_mac_key(Key::TabUp, false)));
        assert!(!e.on_mac_key(Key::TabUp, true).swallow);
        e.reset();
        typ(&mut e, "hel");
        for _ in 0..3 { assert_eq!(e.on_mac_key(Key::Tab, false), SWALLOWED); }
        assert_eq!(replaced(&[e.on_mac_key(Key::TabUp, true)]), ["p"]);
        assert_eq!(e.on_mac_key(Key::Tab, true), SWALLOWED);
        assert_eq!(replaced(&[e.on_mac_key(Key::TabUp, true)]), ["lo"]);
        e.reset();
        typ(&mut e, "hel");
        e.on_mac_key(Key::Tab, false);
        assert_eq!(replaced(&[e.on_mac_key(Key::Char('2'), true)]), ["lo"]);
        assert_eq!(e.on_mac_key(Key::TabUp, false), SWALLOWED);
        for chord in [false, true] {
            e.reset();
            typ(&mut e, "hel");
            e.on_mac_key(Key::Tab, false);
            let a = if chord {
                e.tab_at = Some(Instant::now() - TAB_CHORD_MIN);
                e.on_mac_key(Key::Char('r'), false).actions
            } else { tick_after(&mut e, TAB_HOLD) };
            assert!(a.iter().any(|a| matches!(a, Action::Rewrite(Job::Capture(..)))));
            assert_eq!(e.on_mac_key(Key::TabUp, false), SWALLOWED);
        }
    }

    #[test]
    fn rail_tab_keeps_the_offer_from_key_down_through_a_pause() {
        for mode in [TabKey::Cycle, TabKey::Accept] {
            for rolled in [false, true] {
                let mut e = bare_engine(&[], &[]);
                completers(&mut e, CompleteMode::Pause);
                e.opts.tab_key = mode;
                e.speller = Some(Box::new(CompletingSpeller));
                let mut log = vec![];
                press_str(&mut e, &mut log, "he");
                idle(&mut e, 60);
                press(&mut e, &mut log, Key::Char('l'));
                assert_eq!(labels(&e)[0], "help");
                press(&mut e, &mut log, Key::Tab);
                // The spell checker would promote helium on this pause.
                idle(&mut e, 60);
                if rolled { press(&mut e, &mut log, Key::Char('s')); }
                press(&mut e, &mut log, Key::TabUp);
                if !rolled { press(&mut e, &mut log, Key::Char('s')); }
                assert_eq!(screen(&log), "helps", "{mode:?}, rolled={rolled}");
            }
        }
    }

    #[test]
    fn rail_tab_does_not_apply_a_prediction_that_arrived_after_key_down() {
        let mut e = bare_engine(&[], &[]);
        completers(&mut e, CompleteMode::Pause);
        predictor(&mut e, "held", &["helium"]);
        e.predict.as_ref().unwrap().learn("helium".into());
        learned(&mut e);
        let mut log = vec![];
        press_str(&mut e, &mut log, "hel");
        idle(&mut e, 60);
        assert_eq!(labels(&e)[0], "help");
        press(&mut e, &mut log, Key::Tab);
        learned(&mut e);
        e.on_idle(Instant::now() + Duration::from_millis(30));
        press(&mut e, &mut log, Key::TabUp);
        assert_eq!(screen(&log), "help");
    }

    #[test] fn tab_cycle_puts_each_option_in_the_text_and_wraps_through_the_typed_word() {
        let Some(mut e) = engine() else { return };
        tab_cycle(&mut e);
        let mut log = vec![]; press_str(&mut e, &mut log, "hel");
        assert_eq!(labels(&e), ["help", "hello", "helmet"]);
        for (want, shown) in [("help", Some((0, 3))), ("hello", Some((1, 3))), ("helmet", Some((2, 3))), ("hel", None), ("help", Some((0, 3)))] {
            let o = tap(&mut e, &mut log);
            assert!(o.swallow); assert_eq!(screen(&log), want); assert_eq!(cycle_shown(&o), Some(shown), "{o:?}");
            assert_eq!(e.selected(), shown.map_or(0, |s| s.0));
            assert!(switches(&o).is_empty(), "no input switch while cycling: {o:?}");
            assert!(edits(&o) <= 1, "one edit per tap: {o:?}");
            assert_eq!(labels(&e), ["help", "hello", "helmet"], "the rows stay");
            assert_eq!(e.buffer(), "hel", "the engine's own text is untouched");
        }
        // Shift+Tab goes back, through the typed word
        for want in ["hel", "helmet", "hello"] { let o = press(&mut e, &mut log, Key::TabBack); assert!(o.swallow); assert_eq!(screen(&log), want); }
        // Shift+Down / Shift+Up step the same way
        press(&mut e, &mut log, Key::SelectNext); assert_eq!(screen(&log), "helmet");
        press(&mut e, &mut log, Key::SelectPrev); assert_eq!(screen(&log), "hello");
        assert!(e.is_bubble_key(&Key::TabBack) && e.is_bubble_key(&Key::Nav), "the cycle's keys reach the engine while cycling");
        assert!(!e.is_bubble_key(&Key::Char('x')), "a typing key still passes the platform's field checks");
    }
    #[test] fn tab_cycle_rapid_taps_land_on_the_right_option() {
        let Some(mut e) = engine() else { return };
        tab_cycle(&mut e);
        let mut log = vec![]; press_str(&mut e, &mut log, "hel");
        let ring = ["help", "hello", "helmet", "hel"];
        for n in 1..=11 { tap(&mut e, &mut log); assert_eq!(screen(&log), ring[(n - 1) % 4], "after {n} taps"); }
        // auto-repeat of a held Tab does not spin, nor open the ⌃⌥R rows
        let o = press(&mut e, &mut log, Key::Tab); assert_eq!(o, SWALLOWED);
        for _ in 0..5 { assert_eq!(press(&mut e, &mut log, Key::Tab), SWALLOWED) }
        e.tab_at = e.tab_at.map(|t| t - Duration::from_secs(2));
        assert!(e.on_idle(Instant::now()).is_empty(), "no hold indicator, no rewrite while cycling");
        // 11 taps left helmet in; the release is the twelfth: the typed word
        press(&mut e, &mut log, Key::TabUp);
        assert_eq!(screen(&log), "hel"); assert!(e.cycle.is_some());
    }
    #[test] fn tab_cycle_typing_on_keeps_the_option_and_types_the_key() {
        let Some(mut e) = engine() else { return };
        tab_cycle(&mut e);
        // Space
        let mut log = vec![]; press_str(&mut e, &mut log, "hel"); tap(&mut e, &mut log); tap(&mut e, &mut log);
        let o = press(&mut e, &mut log, key_of(' '));
        assert!(o.swallow); assert_eq!(cycle_shown(&o), Some(None)); assert_eq!(screen(&log), "hello ");
        assert!(e.cycle.is_none()); assert_eq!(e.buffer(), "");
        // ⌃⌥Z after the commit undoes it, as today
        press(&mut e, &mut log, Key::Hotkey(Hotkey::Undo)); assert_eq!(screen(&log), "hel ");
        // a letter: the option stays and the letter follows it
        e.reset(); let mut log = vec![]; press_str(&mut e, &mut log, "hel"); tap(&mut e, &mut log);
        press(&mut e, &mut log, key_of('s')); assert_eq!(screen(&log), "helps"); assert_eq!(e.buffer(), "helps");
        // punctuation and Enter
        e.reset(); let mut log = vec![]; press_str(&mut e, &mut log, "hel"); tap(&mut e, &mut log); tap(&mut e, &mut log); tap(&mut e, &mut log);
        press_str(&mut e, &mut log, ".\n"); assert_eq!(screen(&log), "helmet.\n");
        // Tab rolled into the next key (the key comes before Tab is up): the option goes in and the key keeps it
        e.reset(); let mut log = vec![]; press_str(&mut e, &mut log, "hel"); tap(&mut e, &mut log);
        press(&mut e, &mut log, Key::Tab); press(&mut e, &mut log, key_of('!'));
        let o = press(&mut e, &mut log, Key::TabUp); assert!(edits(&o) == 0, "the release types nothing: {o:?}");
        assert_eq!(screen(&log), "hello!"); assert!(e.cycle.is_none());
        // typing on the typed word (wrapped back to it) just types
        e.reset(); let mut log = vec![]; press_str(&mut e, &mut log, "hel"); for _ in 0..4 { tap(&mut e, &mut log); }
        let o = press(&mut e, &mut log, key_of('i')); assert!(!o.swallow, "{o:?}"); assert_eq!(screen(&log), "heli"); assert!(e.cycle.is_none());
        // Backspace keeps the option, then deletes from it
        e.reset(); let mut log = vec![]; press_str(&mut e, &mut log, "hel"); tap(&mut e, &mut log); tap(&mut e, &mut log);
        press(&mut e, &mut log, Key::Backspace); assert_eq!(screen(&log), "hell"); assert_eq!(e.buffer(), "hell");
    }
    #[test] fn tab_cycle_esc_puts_the_typed_word_back_and_closes_the_bubble() {
        let Some(mut e) = engine() else { return };
        tab_cycle(&mut e);
        let mut log = vec![]; press_str(&mut e, &mut log, "hel"); tap(&mut e, &mut log); tap(&mut e, &mut log);
        let o = press(&mut e, &mut log, Key::Esc);
        assert!(o.swallow); assert_eq!(screen(&log), "hel"); assert!(!e.bubble_visible()); assert!(e.cycle.is_none());
        assert!(switches(&o).is_empty()); assert_eq!(e.buffer(), "hel");
        // and typing goes on as if nothing happened
        press_str(&mut e, &mut log, "p "); assert_eq!(screen(&log), "help ");
        // ⌃⌥Z while cycling does the same
        e.reset(); let mut log = vec![]; press_str(&mut e, &mut log, "hel"); tap(&mut e, &mut log);
        press(&mut e, &mut log, Key::Hotkey(Hotkey::Undo)); assert_eq!(screen(&log), "hel"); assert!(!e.bubble_visible());
    }
    #[test] fn tab_cycle_a_picked_row_is_kept() {
        let Some(mut e) = engine() else { return };
        tab_cycle(&mut e);
        // ⌃⌥3 while option 1 is in the text
        let mut log = vec![]; press_str(&mut e, &mut log, "hel"); tap(&mut e, &mut log);
        let o = press(&mut e, &mut log, Key::Hotkey(Hotkey::Accept(2)));
        assert!(o.swallow); assert_eq!(screen(&log), "helmet"); assert!(e.cycle.is_none()); assert!(!e.bubble_visible());
        // Tab held + 2
        e.reset(); let mut log = vec![]; press_str(&mut e, &mut log, "hel"); tap(&mut e, &mut log);
        press(&mut e, &mut log, Key::Tab); press(&mut e, &mut log, key_of('2')); press(&mut e, &mut log, Key::TabUp);
        assert_eq!(screen(&log), "hello"); assert!(e.cycle.is_none());
        // the row already in the text
        e.reset(); let mut log = vec![]; press_str(&mut e, &mut log, "hel"); tap(&mut e, &mut log);
        let o = press(&mut e, &mut log, Key::Hotkey(Hotkey::Accept(0))); assert_eq!(screen(&log), "help"); assert_eq!(edits(&o), 0, "{o:?}");
    }
    #[test] fn tab_cycle_switches_the_input_source_only_when_a_conversion_is_kept() {
        let Some(mut e) = engine() else { return };
        e.opts.tab_key = TabKey::Cycle;
        let mut log = vec![]; press_str(&mut e, &mut log, "l;ylfu");
        assert_eq!(labels(&e)[0], "สวัสดี"); assert!(matches!(e.bubble[0].kind, BubbleKind::Live { .. }));
        let n = e.bubble.len();
        let o = tap(&mut e, &mut log); assert_eq!(screen(&log), "สวัสดี"); assert!(switches(&o).is_empty()); assert!(!e.thai_active());
        // round the ring (the rows, then the typed keys) and back to the conversion: never a switch
        let mut seen_typed = false;
        for _ in 0..=n { assert!(switches(&tap(&mut e, &mut log)).is_empty()); seen_typed |= screen(&log) == "l;ylfu"; if screen(&log) == "สวัสดี" { break } }
        assert!(seen_typed); assert_eq!(screen(&log), "สวัสดี");
        // Space keeps it: now the input source goes to Thai, once
        let o = press(&mut e, &mut log, key_of(' '));
        assert_eq!(screen(&log), "สวัสดี "); assert_eq!(switches(&o), [InputLang::Thai]);
        // ⌃⌥Z after the commit: the typed keys come back and the input source with them
        let o = press(&mut e, &mut log, Key::Hotkey(Hotkey::Undo));
        assert_eq!(screen(&log), "l;ylfu "); assert_eq!(switches(&o), [InputLang::Latin]);
        // a letter keeps it and is typed in the new layout (a -> ฟ)
        e.reset(); let mut log = vec![]; press_str(&mut e, &mut log, "l;ylfu"); tap(&mut e, &mut log);
        let o = press(&mut e, &mut log, key_of('a'));
        assert_eq!(screen(&log), "สวัสดีฟ"); assert!(switches(&o).contains(&InputLang::Thai));
        // Esc after a conversion was shown: the typed keys back, no switch at all
        e.reset(); e.set_thai_active(false); let mut log = vec![]; press_str(&mut e, &mut log, "l;ylfu"); tap(&mut e, &mut log);
        let o = press(&mut e, &mut log, Key::Esc); assert_eq!(screen(&log), "l;ylfu"); assert!(switches(&o).is_empty());
        assert!(log.iter().all(|(_, o)| switches(o).is_empty()));
    }
    #[test] fn tab_cycle_back_to_the_typed_word_then_space_types_a_space_with_accept_tab_or_space() {
        let Some(mut e) = engine() else { return };
        e.opts.tab_key = TabKey::Cycle; e.opts.accept = AcceptKeys::TabOrSpace;
        let mut log = vec![]; press_str(&mut e, &mut log, "l;ylfu"); tap(&mut e, &mut log);
        press(&mut e, &mut log, Key::TabBack); assert_eq!(screen(&log), "l;ylfu");
        let o = press(&mut e, &mut log, key_of(' ')); assert_eq!(screen(&log), "l;ylfu ", "{o:?}"); assert!(switches(&o).is_empty());
    }
    #[test] fn tab_cycle_over_an_automatic_conversion_cycles_its_alternatives() {
        let Some(mut e) = engine() else { return };
        e.opts.tab_key = TabKey::Cycle; auto_on(&mut e, AutoLevel::Cautious);
        let mut log = vec![]; press_str(&mut e, &mut log, "l;ylfu ");
        assert_eq!(screen(&log), "สวัสดี "); e.set_thai_active(true);
        assert!(matches!(e.bubble[0].kind, BubbleKind::UndoConversion));
        // Tab puts the typed English back, for now: no switch, nothing remembered yet
        let o = tap(&mut e, &mut log); assert_eq!(screen(&log), "l;ylfu "); assert!(switches(&o).is_empty());
        assert!(e.auto_undone.is_empty());
        // typing on keeps it, the same as ⌃⌥Z would: remembered, and the input source goes back to English
        let o = press(&mut e, &mut log, key_of('x'));
        assert_eq!(screen(&log), "l;ylfu x"); assert!(switches(&o).contains(&InputLang::Latin), "{o:?}");
        assert!(e.auto_undone.contains("l;ylfu"));
    }
    #[test] fn tab_cycle_holds_the_rows_still_and_ends_quietly_when_focus_goes() {
        let Some(mut e) = engine() else { return };
        tab_cycle(&mut e); e.opts.complete = CompleteMode::Pause;
        let mut log = vec![]; press_str(&mut e, &mut log, "hel");
        idle(&mut e, 600); assert_eq!(labels(&e), ["help", "hello", "helmet"]);
        tap(&mut e, &mut log);
        e.last_key = Some(Instant::now() - Duration::from_secs(5));
        assert!(e.on_idle(Instant::now()).is_empty(), "a pause tick changes nothing mid-cycle");
        assert_eq!(labels(&e), ["help", "hello", "helmet"]);
        // a click / focus change: the platform resets; what is on screen stays, and nothing switches
        let a = e.reset(); assert!(e.cycle.is_none()); assert!(!a.iter().any(|a| matches!(a, Action::Replace { .. } | Action::SwitchInput(_))));
        assert_eq!(screen(&log), "help");
        // an arrow key keeps the option, then moves the caret
        let mut log = vec![]; press_str(&mut e, &mut log, "hel"); idle(&mut e, 600); tap(&mut e, &mut log); tap(&mut e, &mut log);
        let o = press(&mut e, &mut log, Key::Nav); assert!(!o.swallow); assert_eq!(screen(&log), "hello"); assert!(e.cycle.is_none());
    }
    #[test] fn tab_cycle_over_a_phrase_reaches_back_over_its_words() {
        let Some(mut e) = engine_typo() else { return };
        e.opts.tab_key = TabKey::Cycle;
        // a Guess over two words (⌃⌥G) is one row that rewrites both
        let mut log = vec![]; press_str(&mut e, &mut log, "l;ylfu wx");
        press(&mut e, &mut log, Key::Hotkey(Hotkey::Guess));
        let Some(BubbleItem { kind: BubbleKind::Guess { k, .. }, label }) = e.bubble.first().cloned() else { return eprintln!("SKIP: no guess for this model") };
        assert!(k >= 1, "a phrase: {label}");
        let before = screen(&log);
        tap(&mut e, &mut log); assert_eq!(screen(&log).trim_end(), label, "the whole phrase is in the text");
        tap(&mut e, &mut log); assert_eq!(screen(&log), before, "and back to what was typed");
        tap(&mut e, &mut log); press(&mut e, &mut log, key_of(' '));
        assert_eq!(screen(&log).trim_end(), label);
        press(&mut e, &mut log, Key::Hotkey(Hotkey::Undo)); assert_eq!(screen(&log).trim_end(), before.trim_end(), "Undo takes the phrase back as one");
    }
    #[test] fn tab_cycle_a_thai_run_keeps_its_head() {
        let Some(mut e) = engine() else { return };
        tab_cycle(&mut e); e.set_thai_active(true);
        // ภาษ typed on the Thai layout after another word, no space between: the completion replaces the tail only
        let mut log = vec![]; press_str(&mut e, &mut log, &keys("ไทยภาษ"));
        let Some(i) = e.bubble.iter().position(|b| matches!(&b.kind, BubbleKind::Complete { insert, .. } if insert.ends_with("ภาษา"))) else { return eprintln!("SKIP: no Thai completion: {:?}", labels(&e)) };
        for _ in 0..=i { tap(&mut e, &mut log); }
        assert!(screen(&log).ends_with("ภาษา"), "{}", screen(&log)); assert!(screen(&log).starts_with("ไทย"));
        press(&mut e, &mut log, key_of(' ')); assert!(screen(&log).ends_with("ภาษา "));
    }
    #[test] fn tab_cycle_off_changes_nothing() {
        // every other Tab key choice: the same keys never start a cycle, and Shift+Tab is the app's before a Tab tap
        for t in [TabKey::SpaceApplies, TabKey::Highlight, TabKey::Accept] {
            let Some(mut e) = engine() else { return };
            completers(&mut e, CompleteMode::Typing); e.opts.tab_key = t;
            let mut log = vec![];
            for k in [Key::Char('h'), Key::Char('e'), Key::Char('l'), Key::Tab, Key::TabUp, Key::Tab, Key::TabUp, Key::TabBack, Key::Char('x'), Key::Boundary(Boundary::Space), Key::Char('h'), Key::Char('e'), Key::Char('l'), Key::Esc] {
                let o = press(&mut e, &mut log, k);
                assert!(cycle_shown(&o).is_none(), "{t:?}: {o:?}"); assert!(e.cycle.is_none());
            }
        }
        // the shipped default is not Tab cycle
        assert_ne!(Options::default().tab_key, TabKey::Cycle);
        // with nothing that can go in the text (a rewrite row), Tab cycle highlights like Highlight, then Space
        let Some(mut e) = engine() else { return };
        e.opts.tab_key = TabKey::Cycle; let mut a = vec![];
        e.show(vec![row("Fix typos", RewriteRow::Notice)], &mut a);
        let o = tab(&mut e); assert_eq!(o.actions, vec![Action::Focus(Rail::Tab)]); assert!(e.cycle.is_none());
    }
    // ---------- the bubble on screen always matches the engine's ----------
    /// What the UI shows after `acts`: the last Show's rows, or nothing after a Hide.
    fn on_screen(ui: &mut Vec<BubbleItem>, acts: &[Action]) {
        for a in acts { match a { Action::ShowBubble(items) => *ui = items.clone(), Action::HideBubble => ui.clear(), _ => {} } }
    }
    /// Random keys, pauses and settings: after each, what the UI shows is what the engine thinks is up. A mismatch is
    /// rows left on screen that no later key takes down (the engine sees none to hide).
    #[test] fn fuzz_bubble_on_screen_matches_engine() {
        let Some(mut e) = engine() else { return };
        let mut seed = 0x9E3779B97F4A7C15u64;
        let mut rnd = |n: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; (seed % n) as usize };
        let keys = [Key::Char('d'), Key::Char('a'), Key::Char('s'), Key::Char('h'), Key::Char('l'), Key::Char(';'), Key::Char('y'), Key::Char('f'), Key::Char('u'),
            Key::Backspace, Key::Backspace, Key::Backspace, Key::Boundary(Boundary::Space), Key::Boundary(Boundary::Enter), Key::WordDelete, Key::LineDelete, Key::Esc, Key::Tab, Key::TabUp, Key::Nav, Key::TabBack, Key::SelectNext, Key::Hotkey(Hotkey::Accept(0)), Key::Hotkey(Hotkey::Undo), Key::Char('k'), Key::Char('o'), Key::Char('e')];
        for round in 0..4000 {
            let mode = [CompleteMode::Pause, CompleteMode::Typing][round % 2];
            dash_words(&mut e, mode);
            e.opts.tab_key = [TabKey::Accept, TabKey::SpaceApplies, TabKey::Cycle, TabKey::Highlight][round % 4];
            e.opts.live = round % 3 != 0;
            e.set_thai_active(round % 5 == 0);
            e.speller = (round % 7 < 3).then(|| Box::new(FakeSpeller) as Box<dyn Speller + Send>);
            let mut ui = vec![]; let r = e.reset(); on_screen(&mut ui, &r);
            let mut trail = vec![];
            for _ in 0..40 {
                let acts = if rnd(5) == 0 { trail.push("<Idle>".to_string()); let t = e.last_key.unwrap_or_else(Instant::now); e.on_idle(t + Duration::from_millis(700)) }
                    else { let k = keys[rnd(keys.len() as u64)].clone(); trail.push(format!("{k:?}")); e.on_key(k).actions };
                on_screen(&mut ui, &acts);
                trail.push(format!("  => {:?} word={:?} line={} cycle={}\n", acts.iter().filter(|a| !matches!(a, Action::SpaceKey(_))).map(|a| match a { Action::ShowBubble(i) => format!("Show{:?}", i.iter().map(|b| b.label.clone()).collect::<Vec<_>>()), a => format!("{a:?}") }).collect::<Vec<_>>(), e.word, e.line.len(), e.cycle.is_some()));
                assert_eq!(ui, e.bubble, "round {round}, after {}", trail.join(" "));
            }
        }
    }
    fn dash_words(e: &mut Engine, mode: CompleteMode) {
        completers(e, mode);
        e.en_comp = Some(Completer::new([("dash", 20.0), ("dashboard", 30.0), ("dashing", 10.0), ("day", 40.0), ("dad", 15.0), ("do", 50.0), ("did", 45.0)].iter().map(|(w, f)| (w.to_string(), *f))));
    }
    /// Feed `keys` (`None`: a pause long enough for completions), tracking what the UI shows; it must match the engine.
    fn on_screen_keys(e: &mut Engine, ui: &mut Vec<BubbleItem>, keys: &[Option<Key>]) {
        for k in keys {
            let acts = match k { Some(k) => e.on_key(k.clone()).actions, None => { let t = e.last_key.unwrap_or_else(Instant::now); e.on_idle(t + Duration::from_millis(700)) } };
            on_screen(ui, &acts);
            assert_eq!(*ui, e.bubble, "after {k:?}: {acts:?}");
        }
    }
    #[test] fn backspace_to_empty_takes_the_rows_down() {
        let Some(mut e) = engine() else { return };
        let bs = || Some(Key::Backspace);
        let w = |s: &str| s.chars().map(|c| Some(key_of(c))).collect::<Vec<_>>();
        for mode in [CompleteMode::Pause, CompleteMode::Typing] {
            // the report: rows up for `dash`, Backspace refreshes them, and the refreshed rows are all under the floor.
            // The Hide of the first refresh must reach the screen, not be dropped by the empty second decision
            dash_words(&mut e, mode); let mut ui = vec![]; on_screen(&mut ui, &e.reset());
            on_screen_keys(&mut e, &mut ui, &[w("dash"), vec![None]].concat()); assert!(!ui.is_empty(), "{mode:?}: rows for dash");
            e.opts.floors.completion = 1.1;
            on_screen_keys(&mut e, &mut ui, &[bs()]); assert!(ui.is_empty(), "{mode:?}: gated-out refresh hides");
            on_screen_keys(&mut e, &mut ui, &[bs(), bs(), bs(), None]); assert!(ui.is_empty()); assert_eq!(e.buffer(), "");
            e.opts.floors = Floors::default();
            // dash + 4 x Backspace, quick and with a pause after each
            on_screen(&mut ui, &e.reset());
            on_screen_keys(&mut e, &mut ui, &[w("dash"), vec![None, bs(), bs(), bs(), bs(), None]].concat()); assert!(ui.is_empty());
            on_screen(&mut ui, &e.reset());
            on_screen_keys(&mut e, &mut ui, &[w("dash"), vec![None, bs(), None, bs(), None, bs(), None, bs(), None, None]].concat()); assert!(ui.is_empty());
            // back over a space into the previous word, then through it to empty
            on_screen(&mut ui, &e.reset());
            on_screen_keys(&mut e, &mut ui, &[w("do dash"), vec![None], vec![bs(); 5], vec![None], vec![bs(); 2], vec![None, None]].concat());
            assert!(ui.is_empty()); assert_eq!(e.buffer(), "");
            // a Thai word (wrong layout), then Backspace to empty
            on_screen(&mut ui, &e.reset());
            on_screen_keys(&mut e, &mut ui, &[w(&keys("ภาษา")), vec![None], vec![bs(); 4], vec![None]].concat()); assert!(ui.is_empty());
            // Option+Backspace / Cmd+Backspace over the rows
            for k in [Key::WordDelete, Key::LineDelete] {
                on_screen(&mut ui, &e.reset());
                on_screen_keys(&mut e, &mut ui, &[w("hello dash"), vec![None, Some(k), None]].concat()); assert!(ui.is_empty(), "{mode:?}");
            }
        }
        // a Tab cycle under way, then Backspace to empty
        dash_words(&mut e, CompleteMode::Pause); e.opts.tab_key = TabKey::Cycle; let mut ui = vec![]; on_screen(&mut ui, &e.reset());
        on_screen_keys(&mut e, &mut ui, &[w("dash"), vec![None, Some(Key::Tab), Some(Key::TabUp)]].concat()); assert!(e.cycle.is_some());
        on_screen_keys(&mut e, &mut ui, &[vec![bs(); 12], vec![None, None]].concat()); assert!(ui.is_empty());
    }
}
