//! J2E — live Japanese ↔ English captions from Windows system audio (WASAPI loopback).
//!
//! Pipeline: WASAPI loopback → 16 kHz mono f32 → tinyasr streaming session (ja / en, binary
//! language detection constrained to ja/en on fresh speech; a confirmed switch replays only
//! unfrozen audio) → committed sentences → ZeroPoint-MT pair (ja→en / en→ja, int8 ONNX, beam 4)
//! → TUI (ratatui, Chromophore palette). History lives in SQLite under %LOCALAPPDATA%\J2E.
//!
//! Modes: JA→EN (JA translated, EN passthrough) and EN→JA (EN translated, JA passthrough). Both modes
//! route each utterance by binary source language; the mode only chooses which direction is
//! translated. Every caption event carries the language of the recognizer session it came out of,
//! so a line's language (and whether it gets translated) never depends on the language probe's
//! latest guess.
mod asr;
mod audio;
mod bundle;
mod mt;
mod ort;
mod speaker;
mod store;
mod theme;
mod ui;

use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthChar;

pub enum BgMsg {
    Asr(AsrUi),
    Level(f32),
    Status(String),
    Fatal(String),
    Ready(String),
    MtStatus(Result<(), String>),
    /// The MT worker is gone (stopped, or never loaded): pending lines must stop waiting.
    MtDown(String),
    /// A translation reply, tagged with the request's revision and listening session so a stale or
    /// superseded result can be dropped and never lands in a newer draft, line or session.
    Translation { id: u64, rev: u64, epoch: u64, result: Result<String, String>, ms: u64 },
}

pub enum AsrUi {
    /// tinyasr's final words: never revised again, so they go straight to a transcript line.
    /// `lang` is the language of the recognizer session they came out of (authoritative).
    Commit { words: Vec<WordOut>, speaker: usize, lang: String },
    /// The open (uncommitted) region, replaced whole on every re-decode: `open` from the full-context
    /// re-decode, `tail` from the streaming pass after it, `live` the ready-to-show draft of both.
    Partial { open: Vec<WordOut>, tail: Vec<WordOut>, live: String, lang: String },
    /// Language status. `lang` is the running session's language (the one every caption carries),
    /// `guess` tinylid's latest hypothesis (display only, may still be hedged), `p` that guess's
    /// confidence, `reset` that the session switched and replayed only unfrozen audio — retire
    /// provisional data, never finalized lines.
    Lang { lang: String, guess: String, p: f32, speech_s: f32, sure: bool, reset: bool },
    /// The session `epoch` ended (stop, quit or capture failure). A `Stopped` for an older `epoch` is
    /// stale and must never end the session that replaced it.
    Stopped { epoch: u64 },
}

#[derive(Clone, Debug)]
pub struct WordOut {
    pub text: String,
    pub join: bool,
    pub start: f32,
    pub end: f32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Live,
    History,
    Settings,
}

pub const TAB_LABELS: [&str; 3] = ["Live", "History", "Settings"];
pub const TAB_LABELS_SHORT: [&str; 3] = ["Live", "Hist", "Set"];
/// Number of rows rendered in the combined Settings tab (settings + read-only info); keyboard
/// selection is bounded so j/k never walks off the list.
pub const SETTINGS_ROWS: usize = 9;

/// Which translation mode the transcript uses. Both modes recognize English and Japanese
/// utterance-by-utterance; the mode selects the translation direction and what passes through.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OutputMode {
    /// Japanese speech → English; English speech passes through as English.
    JaEn,
    /// English speech → Japanese; Japanese speech passes through as Japanese.
    EnJa,
}

impl OutputMode {
    /// Persisted setting value.
    pub fn label(self) -> &'static str {
        match self {
            OutputMode::JaEn => "ja-en",
            OutputMode::EnJa => "en-ja",
        }
    }
    /// Display name used in the header, footer, settings and hints.
    pub fn title(self) -> &'static str {
        match self {
            OutputMode::JaEn => "JA→EN",
            OutputMode::EnJa => "EN→JA",
        }
    }
    pub fn short(self) -> &'static str {
        self.title()
    }
    /// Language code of the output text.
    pub fn target(self) -> &'static str {
        match self {
            OutputMode::JaEn => "EN",
            OutputMode::EnJa => "JA",
        }
    }
    /// Model to load at startup: the direction this mode translates.
    pub fn primary_dir(self) -> mt::Dir {
        match self {
            OutputMode::JaEn => mt::Dir::JaEn,
            OutputMode::EnJa => mt::Dir::EnJa,
        }
    }
    pub fn next(self) -> OutputMode {
        match self {
            OutputMode::JaEn => OutputMode::EnJa,
            OutputMode::EnJa => OutputMode::JaEn,
        }
    }
    /// Translation direction needed for a source language, or `None` when it already matches output.
    pub fn dir_for(self, src: &str) -> Option<mt::Dir> {
        match (self, src) {
            (OutputMode::JaEn, "ja") => Some(mt::Dir::JaEn),
            (OutputMode::EnJa, "en") => Some(mt::Dir::EnJa),
            _ => None,
        }
    }
}

impl Tab {
    pub fn from_idx(i: usize) -> Tab {
        match i {
            0 => Tab::Live,
            1 => Tab::History,
            _ => Tab::Settings,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HitTarget {
    Tab(Tab),
    Line(usize),
    HistRow(usize),
    Setting(usize),
    HelpToggle,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct HitRegion {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub target: HitTarget,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StatusKind {
    Info,
    Ok,
    Warn,
    Err,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LineState {
    /// Source-language pass-through (no translation needed in the active output mode).
    Source,
    Translating,
    Done,
    /// Translation off (no translation was ever attempted).
    Untranslated,
    /// Translation unavailable or failed: the source stays on screen and `en` carries the reason,
    /// so a dead MT worker never looks like "translation off" or a permanent "translating…".
    Unavailable,
}

/// Wrapped screen rows of the Live transcript (two aligned columns), cached across redraws:
/// keyed by the column widths, the 'c' view cutoff and a fingerprint of the visible lines, so an
/// unchanged animation frame rewraps nothing.
pub struct LiveRows {
    lw: usize,
    rw: usize,
    cut: usize,
    stamp: u64,
    /// narrow layout was showing the spoken source (the `s` toggle): part of the cache key
    src_view: bool,
    pub rows: Vec<ratatui::text::Line<'static>>,
}

pub struct Line {
    pub id: u64,
    pub db_id: Option<i64>,
    pub lang: String,
    pub p: f32,
    pub speaker: usize,
    pub src: String,
    pub en: String,
    pub t0: f32,
    pub state: LineState,
}

pub struct App {
    pub tab: Tab,
    pub lines: Vec<Line>,
    /// live draft of the open region (shown in the ticker, retired by the next commit)
    pub partial: String,
    /// most recent detected speaker (shown on the live ticker divider)
    pub last_speaker: usize,
    /// speculative translation of the open (uncommitted) sentence
    pub live_src: String,
    pub live_en: String,
    live_sent: String,
    live_pending: bool,
    /// language of the current draft (a preview is only made for a Japanese draft)
    live_lang: String,
    /// the last preview failed: the ticker says so instead of showing a reason string as English
    pub live_err: bool,
    /// revision of the current draft: bumped whenever the draft is retired or a new preview is
    /// requested, so a reply for an older draft is dropped instead of overwriting the ticker
    live_rev: u64,
    live_at: Instant,
    pub listening: bool,
    started_at: Option<Instant>,
    pub cur_lang: String,
    pub cur_p: f32,
    pub lang_sure: bool,
    /// tinylid's latest hypothesis while it is still hedged (display only; never the active language)
    pub lang_guess: String,
    pub level: f32,
    level_smooth: f32,
    pub trans_on: bool,
    pub out_mode: OutputMode,
    pub beam: usize,
    pub threads: usize,
    pub history: Vec<store::HistRow>,
    pub hist_sel: usize,
    pub hist_scroll: usize,
    pub hist_filter: Option<String>,
    pub filter_typing: bool,
    pub settings_sel: usize,
    /// index into `lines` of the first line the Live view shows ('c' sets it to `lines.len()`).
    /// Lines before it are off-screen only: their SQLite rows and in-flight translations survive.
    pub view_cut: usize,
    /// narrow Live layout: show the spoken source instead of the English (`s` toggles it).
    /// Ignored where the two aligned columns already show both texts.
    pub src_view: bool,
    /// top wrapped row the Live view shows (ignored while `follow` bottom-anchors it)
    pub scroll: usize,
    pub follow: bool,
    /// captions that landed below a paused Live view: counted, never scrolled to
    pub new_since_pause: usize,
    pub show_help: bool,
    pub status: String,
    pub status_kind: StatusKind,
    pub hit_regions: std::cell::RefCell<Vec<HitRegion>>,
    pub hover_target: Option<HitTarget>,
    pub dev_info: String,
    pub models_ready: bool,
    pub mt_ready: bool,
    /// the MT worker is gone: no request can run, so lines show a truthful unavailable state
    pub mt_down: bool,
    pub langs_info: String,
    pub frame: u64,
    pub max_scroll: std::cell::Cell<usize>,
    /// wrapped rows the Live transcript area showed last draw (the Page step)
    pub view_rows: std::cell::Cell<usize>,
    /// cached wrapped Live rows
    pub live_rows: std::cell::RefCell<LiveRows>,
    /// how often the Live rows were (re)wrapped — redraw-cost counter for tests
    pub wrap_passes: std::cell::Cell<u64>,
    store: Option<store::Store>,
    session_id: Option<i64>,
    next_id: u64,
    asr_tx: SyncSender<asr::AsrMsg>,
    mt: mt::MtHandle,
    bg_tx: Sender<BgMsg>,
    bg_rx: Receiver<BgMsg>,
    cap: Option<audio::Capture>,
    /// identity of the running listening session (bumped on every start): stops and `Stopped`
    /// events are scoped to it, so repeated Stop/Quit input can never stomp a newer session.
    epoch: u64,
    /// a stop has been requested for `epoch`; repeated stops are no-ops
    stopping: bool,
    /// a capture that failed after its `Start` was accepted: (epoch, message kept on screen)
    startup_err: Option<(u64, String)>,
    quit: bool,
    last_lang: String,
    /// when the last level sample arrived (decay meter when silent)
    last_level: Instant,
    /// diagnostics: last message from a worker, stall warning latch, heartbeat file timer
    last_bg: Instant,
    stall_warned: bool,
    last_hb: Instant,
}

impl App {
    pub fn new() -> App {
        let data = data_dir();
        let models = models_dir();
        let bin = data.join("bin");
        let _ = std::fs::create_dir_all(&data);
        let store = store::Store::open(&data.join("state.db")).ok();

        let mut trans_on = true;
        let mut out_mode = OutputMode::JaEn;
        let mut beam = 4usize;
        let mut last_lang = "ja".to_string();
        if let Some(st) = &store {
            if st.get_setting("translate").as_deref() == Some("off") {
                trans_on = false;
            }
            if let Some(v) = st.get_setting("output_mode") {
                out_mode = match v.as_str() {
                    // accept the pre-rename values too ("en" = English output = JA→EN)
                    "en-ja" | "ja" => OutputMode::EnJa,
                    _ => OutputMode::JaEn,
                };
            }
            if let Some(v) = st.get_setting("beam").and_then(|s| s.parse::<usize>().ok()) {
                beam = if v == 1 { 1 } else { 4 };
            }
            if let Some(v) = st.get_setting("last_lang") {
                if v == "en" || v == "ja" {
                    last_lang = v;
                }
            }
        }
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(8);

        let (bg_tx, bg_rx) = channel::<BgMsg>();
        let (asr_tx, asr_rx) = sync_channel::<asr::AsrMsg>(ASR_QUEUE);
        let (mt, mt_rx) = mt::mt_channel();

        asr::spawn(models.clone(), threads, asr_rx, bg_tx.clone());
        let mt_models = models.clone();
        let dll = find_ort_dll(&bin);
        let mt_tx_bg = bg_tx.clone();
        let initial_mt = out_mode.primary_dir();
        std::thread::Builder::new()
            .name("j2e-mt".into())
            .stack_size(8 << 20)
            .spawn(move || mt::worker(mt_models, dll, threads.min(4) as i32, initial_mt, mt_rx, mt_tx_bg))
            .expect("spawn mt thread");

        App {
            tab: Tab::Live,
            lines: Vec::new(),
            partial: String::new(),
            last_speaker: 0,
            live_src: String::new(),
            live_en: String::new(),
            live_sent: String::new(),
            live_pending: false,
            live_lang: String::new(),
            live_err: false,
            live_rev: 0,
            live_at: Instant::now() - Duration::from_secs(5),
            listening: false,
            started_at: None,
            cur_lang: last_lang.clone(),
            cur_p: 0.0,
            lang_sure: false,
            lang_guess: String::new(),
            level: 0.0,
            level_smooth: 0.0,
            trans_on,
            out_mode,
            beam,
            threads,
            history: Vec::new(),
            hist_sel: 0,
            hist_scroll: 0,
            hist_filter: None,
            filter_typing: false,
            settings_sel: 0,
            view_cut: 0,
            src_view: false,
            scroll: 0,
            follow: true,
            new_since_pause: 0,
            show_help: false,
            status: "Starting…".into(),
            status_kind: StatusKind::Info,
            hit_regions: std::cell::RefCell::new(Vec::new()),
            hover_target: None,
            dev_info: "—".into(),
            models_ready: false,
            mt_ready: false,
            mt_down: false,
            langs_info: String::new(),
            frame: 0,
            max_scroll: std::cell::Cell::new(0),
            view_rows: std::cell::Cell::new(0),
            live_rows: std::cell::RefCell::new(LiveRows {
                lw: 0,
                rw: 0,
                cut: 0,
                stamp: 0,
                src_view: false,
                rows: Vec::new(),
            }),
            wrap_passes: std::cell::Cell::new(0),
            store,
            session_id: None,
            next_id: 1,
            asr_tx,
            mt,
            bg_tx,
            bg_rx,
            cap: None,
            epoch: 0,
            stopping: false,
            startup_err: None,
            quit: false,
            last_lang,
            last_level: Instant::now(),
            last_bg: Instant::now(),
            stall_warned: false,
            last_hb: Instant::now(),
        }
    }

    pub fn hovered(&self, target: HitTarget) -> bool {
        self.hover_target == Some(target)
    }

    pub fn clear_hits(&self) {
        self.hit_regions.borrow_mut().clear();
    }

    pub fn push_hit(&self, x: u16, y: u16, w: u16, h: u16, target: HitTarget) {
        if w > 0 && h > 0 {
            self.hit_regions.borrow_mut().push(HitRegion { x, y, w, h, target });
        }
    }

    pub fn hit_at(&self, x: u16, y: u16) -> Option<HitTarget> {
        for r in self.hit_regions.borrow().iter() {
            if x >= r.x && x < r.x.saturating_add(r.w) && y >= r.y && y < r.y.saturating_add(r.h) {
                return Some(r.target);
            }
        }
        None
    }

    pub fn flash(&mut self, msg: impl Into<String>, kind: StatusKind) {
        self.status = msg.into();
        self.status_kind = kind;
    }

    pub fn is_animating(&self) -> bool {
        self.listening || !self.models_ready
    }

    /// Elapsed listening time in whole seconds.
    pub fn elapsed_s(&self) -> u64 {
        self.started_at.map(|t| t.elapsed().as_secs()).unwrap_or(0)
    }

    pub fn level_bars(&self) -> usize {
        (self.level_smooth * 8.0).round().clamp(0.0, 8.0) as usize
    }

    pub fn save_setting(&self, key: &str, val: &str) {
        if let Some(st) = &self.store {
            st.set_setting(key, val);
        }
    }

    fn drain_msgs(&mut self) -> bool {
        let mut any = false;
        loop {
            let m = match self.bg_rx.try_recv() {
                Ok(m) => m,
                Err(_) => break,
            };
            any = true;
            self.last_bg = Instant::now();
            if self.stall_warned {
                self.stall_warned = false;
                if self.status.starts_with("No updates from") {
                    self.flash("Updates resumed", StatusKind::Info);
                }
            }
            match m {
                BgMsg::Level(v) => {
                    self.level = v;
                    self.last_level = Instant::now();
                }
                BgMsg::Status(s) => self.flash(s, StatusKind::Info),
                BgMsg::Fatal(s) => self.flash(format!("Error: {s}"), StatusKind::Err),
                BgMsg::Ready(langs) => {
                    self.models_ready = true;
                    self.langs_info = langs;
                    if self.store.is_some() {
                        self.flash("Ready — press Space to listen", StatusKind::Ok);
                    } else {
                        self.flash("Ready — history storage unavailable; captions won't be saved", StatusKind::Err);
                    }
                }
                BgMsg::MtStatus(r) => match r {
                    Ok(()) => {
                        self.mt_ready = true;
                        self.mt_down = false;
                    }
                    Err(e) => {
                        self.mt_ready = false;
                        self.flash(format!("MT load failed: {e}"), StatusKind::Err);
                        self.mt_fail_pending("MT model not loaded");
                    }
                },
                BgMsg::MtDown(why) => {
                    self.mt_ready = false;
                    self.flash(format!("Translation unavailable: {why}"), StatusKind::Err);
                    self.mt_fail_pending(&why);
                }
                BgMsg::Translation { id, rev, epoch, result, ms } => {
                    self.on_translation(id, rev, epoch, result, ms);
                }
                BgMsg::Asr(ev) => self.on_asr(ev),
            }
        }
        any
    }

    /// Hand a request to the bounded MT hand-off. A gone worker (queue closed) is flagged once and
    /// its waiting lines are retired, so nothing is left on `translating…` forever; a committed line
    /// evicted by an overloaded backlog gets an explicit unavailable result on that line.
    fn mt_send(&mut self, req: mt::MtReq) -> bool {
        if self.mt_down {
            return false;
        }
        match self.mt.send(req) {
            Err(()) => {
                self.mt_ready = false;
                self.mt_fail_pending("MT worker stopped");
                false
            }
            Ok(None) => true,
            Ok(Some(mt::MtReq::Translate { id, rev, epoch, .. })) => {
                self.on_translation(
                    id,
                    rev,
                    epoch,
                    Err(format!("MT backlog over {} queued lines", mt::MAX_PENDING_FINALS)),
                    0,
                );
                self.flash("Translation backlog — a queued line was dropped", StatusKind::Warn);
                true
            }
        }
    }

    /// The worker is gone: every line still marked `translating…` gets a truthful unavailable
    /// state (its source is untouched) and the in-flight preview is retired.
    fn mt_fail_pending(&mut self, why: &str) {
        self.mt_down = true;
        let msg = format!("translation unavailable: {why}");
        let mut save_failed = false;
        for line in self.lines.iter_mut().filter(|l| l.state == LineState::Translating) {
            line.en = msg.clone();
            line.state = LineState::Unavailable;
            if let (Some(st), Some(db)) = (&self.store, line.db_id)
                && st.set_line_en(db, &line.en).is_err()
            {
                save_failed = true;
            }
        }
        if save_failed {
            self.flash("Translation save failed (state.db)", StatusKind::Warn);
        }
        // the preview in flight died with the worker: drop it (and its revision)
        self.live_pending = false;
        self.live_rev = self.live_rev.wrapping_add(1);
    }

    fn on_translation(&mut self, id: u64, rev: u64, epoch: u64, result: Result<String, String>, ms: u64) {
        if id == 0 {
            // live (speculative) translation of the open draft: only the reply for the current
            // draft revision in this session may fill the ticker, so an older preview can never
            // overwrite a newer draft or reappear after Stop/restart
            if rev != self.live_rev || epoch != self.epoch || self.live_src.is_empty() {
                return;
            }
            self.live_pending = false;
            match result {
                Ok(en) => {
                    self.live_en = en;
                    self.live_err = false;
                }
                // never store the failure reason as if it were English text: flag it, so the
                // ticker says "unavailable" instead of passing an error off as a translation
                Err(_) => {
                    self.live_en.clear();
                    self.live_err = true;
                }
            }
            let _ = ms;
            return;
        }
        if let Some(line) = self.lines.iter_mut().find(|l| l.id == id) {
            // a reply from an earlier session must not land in a line that replaced it
            if epoch != self.epoch {
                return;
            }
            match result {
                Ok(en) => {
                    line.en = en;
                    line.state = LineState::Done;
                }
                Err(e) => {
                    line.en = format!("(translation error: {e})");
                    line.state = LineState::Unavailable;
                }
            }
            let save_failed = match (&self.store, line.db_id) {
                (Some(st), Some(db)) => st.set_line_en(db, &line.en).is_err(),
                _ => false,
            };
            if save_failed {
                self.flash("Translation save failed (state.db)", StatusKind::Warn);
            }
            let _ = ms;
        }
    }

    fn on_asr(&mut self, ev: AsrUi) {
        match ev {
            // A commit is final: it becomes a transcript line at once, whatever it holds — a short
            // unpunctuated fragment is a line too, never buffered waiting for a second sentence.
            // Its language comes from the recognizer session, not from the language probe.
            AsrUi::Commit { words, speaker, lang } => {
                let lang = if lang.is_empty() { "ja".to_string() } else { lang };
                let text = join_words(&words, &lang, false);
                let text = text.trim().to_string();
                if text.is_empty() {
                    return;
                }
                if speaker > 0 {
                    self.last_speaker = speaker;
                }
                let t0 = words.first().map(|w| w.start).unwrap_or(0.0);
                // the draft the commit completes is retired, so a stale ticker cannot linger beside it
                self.clear_draft();
                self.push_line(text, speaker, t0, lang);
            }
            AsrUi::Partial { open, tail, live, lang } => {
                let lang = if lang.is_empty() { "ja".to_string() } else { lang };
                let mut s = join_words(&open, &lang, false);
                let t = join_words(&tail, &lang, !s.is_empty());
                if !s.is_empty() && !t.is_empty() && !s.ends_with(' ') && !t.starts_with(' ') {
                    if lang == "en" {
                        s.push(' ');
                    }
                }
                s.push_str(&t);
                // one replaceable draft: every re-decode replaces the ticker whole
                self.partial = s;
                // every *actual* draft change retires the preview of the old text at once — even
                // when the throttle lets no new request out now — so a reply for text A can
                // never be drawn under text B
                if live.trim_start_matches('…') != self.live_text() || lang != self.live_lang {
                    self.live_en.clear();
                    self.live_err = false;
                    self.live_sent.clear();
                    self.live_pending = false;
                    self.live_rev = self.live_rev.wrapping_add(1);
                }
                self.live_src = live;
                self.live_lang = lang;
                self.pump_preview();
            }
            AsrUi::Lang { lang, guess, p, speech_s, sure, reset } => {
                // `lang` is the running recognizer's language, the language every caption carries;
                // a hedged probe only annotates it, so it can never turn ja translation off.
                if guess == lang {
                    self.cur_p = p;
                }
                self.cur_lang = lang;
                self.lang_guess = guess;
                self.lang_sure = sure;
                if reset {
                    // the session switched and replayed only unfrozen audio: retire provisional data,
                    // never a finalized line or a saved history row
                    self.clear_draft();
                }
                let _ = speech_s;
            }
            AsrUi::Stopped { epoch } => {
                // a stop from an older session must never end the session that replaced it
                if epoch != self.epoch {
                    return;
                }
                // a capture whose startup failed keeps its error on screen: it outranks the
                // worker's "Listening" status that its ended session reported on the way in
                if let Some((started, msg)) = self.startup_err.take() {
                    if started == epoch {
                        self.flash(msg, StatusKind::Err);
                    }
                }
                self.stopping = false;
                self.listening = false;
                self.started_at = None;
                self.clear_draft();
                self.level = 0.0;
                self.cap = None;
                let end_failed = match (self.store.as_ref(), self.session_id.take()) {
                    (Some(st), Some(sid)) => st.end_session(sid).is_err(),
                    _ => false,
                };
                // an error (e.g. the capture device failed) stays on screen instead of being
                // overwritten by the idle hint
                if self.status_kind != StatusKind::Err {
                    if end_failed {
                        self.flash("Session end not saved (state.db)", StatusKind::Warn);
                    } else {
                        self.flash("Stopped — press Space to listen", StatusKind::Info);
                    }
                }
            }
        }
    }

    /// Transcript lines currently on screen (everything after the 'c' view cutoff).
    pub fn vis_lines(&self) -> &[Line] {
        &self.lines[self.view_cut.min(self.lines.len())..]
    }

    /// Top wrapped row the Live view shows: bottom-anchored while following, else the paused row.
    pub fn scroll_top(&self) -> usize {
        let max = self.max_scroll.get();
        if self.follow {
            max
        } else {
            self.scroll.min(max)
        }
    }

    /// Move the Live view by `delta` wrapped screen rows; reaching the bottom resumes follow.
    pub fn scroll_rows(&mut self, delta: isize) {
        let max = self.max_scroll.get();
        let next = (self.scroll_top() as isize + delta).clamp(0, max as isize) as usize;
        self.scroll = next;
        self.set_follow(next >= max);
    }

    /// 'g' / Home: top of the transcript.
    pub fn scroll_home(&mut self) {
        self.scroll = 0;
        self.set_follow(self.max_scroll.get() == 0);
    }

    /// 'G' / End: bottom of the transcript, following again.
    pub fn scroll_end(&mut self) {
        self.scroll = self.max_scroll.get();
        self.set_follow(true);
    }

    fn set_follow(&mut self, follow: bool) {
        self.follow = follow;
        if follow {
            self.new_since_pause = 0;
        }
    }

    /// Wrapped rows of the Live transcript, rebuilt only when the column widths, the 'c' cutoff or
    /// the visible content change (an unchanged redraw rewraps nothing). `wrap_passes` counts the
    /// rebuilds. `rw == 0` is the narrow layout: one full-width column (see `draw_live`).
    pub fn live_rows(&self, lw: usize, rw: usize) -> std::cell::Ref<'_, LiveRows> {
        let cut = self.view_cut.min(self.lines.len());
        let stamp = live_stamp(&self.lines[cut..], cut);
        // the `s` toggle only exists in the narrow layout, where the columns are gone
        let sv = rw == 0 && self.src_view;
        {
            let mut c = self.live_rows.borrow_mut();
            if c.lw != lw || c.rw != rw || c.cut != cut || c.stamp != stamp || c.src_view != sv {
                let mut rows: Vec<ratatui::text::Line<'static>> = Vec::new();
                let mut prev_speaker: Option<usize> = None;
                for l in &self.lines[cut..] {
                    if l.speaker > 0 && prev_speaker != Some(l.speaker) {
                        rows.push(speaker_header(l.speaker));
                    }
                    prev_speaker = Some(l.speaker);
                    // Per-line source language stays fixed-width; the speaker name is a full-width
                    // header above its block so the spoken and output columns share one left edge.
                    let bar = theme::speaker_bar(l.speaker);
                    let lang = ratatui::text::Span::styled(
                        format!("{} ", l.lang.to_uppercase()),
                        theme::dim(),
                    );
                    if rw == 0 {
                        // narrow: the output gets the whole window; the source is the fallback
                        let mut spans = vec![lang];
                        spans.extend(narrow_body(l, sv));
                        push_one_col_gutter(&mut rows, bar, spans, lw);
                        continue;
                    }
                    let mut left = vec![lang];
                    left.push(ratatui::text::Span::styled(l.src.clone(), theme::text()));
                    if l.state == LineState::Source {
                        // pass-through has no translation to pair with: it owns the whole row
                        push_one_col_gutter(&mut rows, bar, left, lw + 3 + rw);
                        continue;
                    }
                    let right: Vec<ratatui::text::Span<'static>> = match l.state {
                        LineState::Source => Vec::new(),
                        LineState::Translating => {
                            vec![ratatui::text::Span::styled("translating…", theme::dim())]
                        }
                        LineState::Done => {
                            vec![ratatui::text::Span::styled(l.en.clone(), theme::desc())]
                        }
                        LineState::Untranslated => vec![ratatui::text::Span::styled(
                            "translation off (press t)",
                            theme::dim(),
                        )],
                        LineState::Unavailable => {
                            vec![ratatui::text::Span::styled(l.en.clone(), theme::dim())]
                        }
                    };
                    push_two_col_gutter(&mut rows, bar, left, right, lw, rw);
                }
                c.rows = rows;
                c.lw = lw;
                c.rw = rw;
                c.cut = cut;
                c.stamp = stamp;
                c.src_view = sv;
                self.wrap_passes.set(self.wrap_passes.get() + 1);
            }
        }
        self.live_rows.borrow()
    }

    /// 'c': clear the *screen* only. Saved rows stay in state.db, and lines still waiting on a
    /// translation stay in memory (hidden) so the result still lands in SQLite.
    pub fn request_clear(&mut self) {
        self.lines.retain(|l| l.state == LineState::Translating);
        self.view_cut = self.lines.len();
        self.clear_draft();
        self.scroll = 0;
        self.set_follow(true);
        self.flash("Screen cleared · saved history kept (tab 2 to review)", StatusKind::Info);
    }

    /// Draft text the preview translates: the ticker fragment without its leading ellipsis.
    fn live_text(&self) -> &str {
        self.live_src.trim_start_matches('…')
    }

    /// Ask for the greedy preview of the current draft, at most one request per throttle window.
    /// Called on every re-decode *and* on every tick, so a draft that simply stayed unchanged gets
    /// its preview once the window has passed, without waiting for another ASR update.
    fn pump_preview(&mut self) {
        if !self.trans_on || self.mt_down || self.live_pending {
            return;
        }
        let Some(dir) = self.out_mode.dir_for(&self.live_lang) else { return };
        let text = self.live_text().to_string();
        if text.is_empty() || text == self.live_sent || self.live_lang.is_empty() || self.live_at.elapsed() < LIVE_THROTTLE {
            return;
        }
        self.live_rev = self.live_rev.wrapping_add(1);
        self.live_sent = text.clone();
        self.live_pending = true;
        self.live_at = Instant::now();
        let req = mt::MtReq::Translate {
            id: 0,
            rev: self.live_rev,
            epoch: self.epoch,
            text,
            beam: 1,
            dir,
        };
        if !self.mt_send(req) {
            self.live_pending = false;
        }
    }

    /// Drop the live draft and its speculative translation (the open region moved on or ended).
    /// Bumping the draft revision makes any preview still in flight stale: its reply is dropped
    /// rather than filling the ticker of a draft it never belonged to.
    fn clear_draft(&mut self) {
        self.partial.clear();
        self.live_src.clear();
        self.live_en.clear();
        self.live_sent.clear();
        self.live_lang.clear();
        self.live_err = false;
        self.live_pending = false;
        self.live_at = Instant::now() - Duration::from_secs(5);
        self.live_rev = self.live_rev.wrapping_add(1);
    }

    fn push_line(&mut self, text: String, speaker: usize, t0: f32, lang: String) {
        if text.is_empty() {
            return;
        }
        let id = self.next_id;
        self.next_id += 1;
        let lang = if lang.is_empty() { "ja".to_string() } else { lang };
        let p = self.cur_p;
        let dir = self.out_mode.dir_for(&lang);
        let (en, state) = if dir.is_none() {
            // already in the output language: passthrough line, no translation needed
            (text.clone(), LineState::Source)
        } else if self.trans_on {
            if self.mt_down {
                ("translation unavailable: MT worker stopped".to_string(), LineState::Unavailable)
            } else {
                (String::new(), LineState::Translating)
            }
        } else {
            (String::new(), LineState::Untranslated)
        };
        let saved = match (&self.store, self.session_id) {
            (Some(st), Some(sid)) => Some(st.insert_line(sid, &lang, p, &text, &en, speaker)),
            _ => None,
        };
        let db_id = match saved {
            Some(Ok(db)) => Some(db),
            Some(Err(e)) => {
                self.flash(format!("History save failed: {e}"), StatusKind::Err);
                None
            }
            None => None,
        };
        self.lines.push(Line { id, db_id, lang, p, speaker, src: text.clone(), en, t0, state });
        if let Some(dir) = dir
            && self.trans_on
            && !self.mt_down
        {
            let req = mt::MtReq::Translate { id, rev: 0, epoch: self.epoch, text, beam: self.beam, dir };
            self.mt_send(req);
        }
        if !self.follow {
            // landed below a paused view: counted for the header, never scrolled to
            self.new_since_pause += 1;
        }
    }

    fn cycle_output_mode(&mut self) {
        let mode = self.out_mode.next();
        self.out_mode = mode;
        self.save_setting("output_mode", mode.label());
        // the draft's speculative translation was for the old direction: retire it and let the
        // next tick ask in the new direction (settled lines are never rewritten)
        self.live_en.clear();
        self.live_err = false;
        self.live_sent.clear();
        self.live_pending = false;
        self.live_rev = self.live_rev.wrapping_add(1);
        self.pump_preview();
        let msg = match mode {
            OutputMode::JaEn => "Mode JA→EN · JA translated, EN passthrough",
            OutputMode::EnJa => "Mode EN→JA · EN translated, JA passthrough",
        };
        self.flash(msg, StatusKind::Info);
    }

    fn toggle_listen(&mut self) {
        if self.listening {
            self.request_stop();
            return;
        }
        if !self.models_ready {
            self.flash("Models still loading…", StatusKind::Warn);
            return;
        }
        let epoch = self.epoch + 1;
        // Both output modes run binary ja/en detection; open in the last source language.
        let start_lang = self.last_lang.clone();
        let start = asr::AsrMsg::Start {
            beam: self.beam,
            start_lang: start_lang.clone(),
            epoch,
        };
        // `start_loopback` queues that `Start` before the capture thread exists, so `Start` always
        // precedes this capture's `Audio` and `End`; nothing is announced unless it was accepted.
        match audio::start_loopback(self.asr_tx.clone(), self.bg_tx.clone(), start) {
            Ok((cap, desc)) => {
                self.epoch = epoch;
                self.stopping = false;
                self.cap = Some(cap);
                self.dev_info = desc;
                self.listening = true;
                self.started_at = Some(Instant::now());
                self.lines.clear();
                self.view_cut = 0;
                self.clear_draft();
                self.scroll = 0;
                self.set_follow(true);
                self.cur_p = 0.0;
                let opened = self.store.as_ref().map(|s| s.new_session(&start_lang));
                self.session_id = match opened {
                    Some(Ok(id)) => Some(id),
                    Some(Err(e)) => {
                        self.flash(format!("History session unavailable: {e}"), StatusKind::Err);
                        None
                    }
                    None => None,
                };
                self.tab = Tab::Live;
                if self.session_id.is_some() {
                    self.flash("Listening · loopback", StatusKind::Ok);
                } else if self.store.is_some() {
                    self.flash("Listening · loopback — history not saving", StatusKind::Warn);
                } else {
                    self.flash("Listening · loopback — history storage unavailable", StatusKind::Warn);
                }
            }
            // the worker never saw a Start: no session exists, so nothing is ended and Listening
            // is never announced
            Err(audio::StartError::NotQueued(e)) => {
                self.flash(format!("ASR worker still busy — press Space again ({e})"), StatusKind::Warn);
            }
            // `Start` was accepted but the device never opened: end that session so it cannot sit
            // listening on silence, and keep the error on screen when its `Stopped` lands
            Err(audio::StartError::Device(e)) => {
                self.epoch = epoch;
                self.stopping = false;
                self.startup_err = Some((epoch, format!("Audio capture error: {e}")));
                let _ = self.asr_tx.try_send(asr::AsrMsg::End { epoch });
                self.flash(format!("Audio capture error: {e}"), StatusKind::Err);
            }
        }
    }

    /// Ask this session's capture to stop and flush its tail. Non-blocking and idempotent: the
    /// capture thread ends the ASR stream itself (flush → `End` → final `Commit`s → `Stopped`),
    /// and repeated Stop/Quit input never touches a newer session.
    fn request_stop(&mut self) {
        if !self.listening || self.stopping {
            return;
        }
        self.stopping = true;
        match self.cap.as_mut() {
            Some(c) => c.request_stop(),
            // no capture handle left: ask the worker to finish the session directly
            None => {
                if self.asr_tx.try_send(asr::AsrMsg::End { epoch: self.epoch }).is_err() {
                    self.flash("ASR worker busy — stop not delivered", StatusKind::Warn);
                }
            }
        }
        self.flash("Stopping…", StatusKind::Info);
    }

    /// Quit/shutdown: request the session-scoped stop, then drain the final ASR events (the flushed
    /// tail `Commit` and `Stopped`) before closing the history session — bounded, never racy.
    fn shutdown(&mut self) {
        if self.listening {
            self.request_stop();
            let deadline = Instant::now() + Duration::from_secs(6);
            while self.listening && Instant::now() < deadline {
                self.drain_msgs();
                if self.listening {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        if let Some(mut c) = self.cap.take() {
            // the drain above is bounded, and so is this join: a wedged device must not hang exit
            c.halt_within(QUIT_JOIN_GRACE);
        }
        // land anything queued behind `Stopped` (nothing is thrown away half-written)
        self.drain_msgs();
        if let (Some(st), Some(sid)) = (self.store.as_ref(), self.session_id.take()) {
            let _ = st.end_session(sid);
        }
    }

    fn load_history(&mut self) {
        if let Some(st) = &self.store {
            let was_empty = self.history.is_empty();
            self.history = st.history(self.hist_filter.as_deref());
            if was_empty {
                self.hist_sel = self.history.len().saturating_sub(1);
            }
            if self.hist_sel >= self.history.len() {
                self.hist_sel = self.history.len().saturating_sub(1);
            }
        }
    }

    pub fn transcript_text(&self) -> String {
        let mut out = String::new();
        for l in self.vis_lines() {
            out.push_str(&format!("[{}]{} ", l.lang.to_uppercase(), spk_tag(l.speaker)));
            out.push_str(&l.src);
            out.push('\n');
            if !l.en.is_empty() && l.en != l.src {
                out.push_str("  → ");
                out.push_str(&l.en);
                out.push('\n');
            }
        }
        out
    }

    pub fn history_text(&self) -> String {
        let mut out = String::new();
        for r in &self.history {
            out.push_str(&format!("[{}]{} {}\n", r.lang.to_uppercase(), spk_tag(r.speaker), r.src));
            if !r.en.is_empty() && r.en != r.src {
                out.push_str("  → ");
                out.push_str(&r.en);
                out.push('\n');
            }
        }
        out
    }

    fn copy(&mut self, text: &str) {
        if text.trim().is_empty() {
            self.flash("Nothing to copy", StatusKind::Warn);
            return;
        }
        match copy_to_clipboard(text) {
            Ok(()) => self.flash("Copied to clipboard", StatusKind::Ok),
            Err(e) => self.flash(format!("Clipboard error: {e}"), StatusKind::Err),
        }
    }

    fn export(&mut self, text: &str) {
        if text.trim().is_empty() {
            self.flash("Nothing to export", StatusKind::Warn);
            return;
        }
        let dir = data_dir().join("exports");
        let _ = std::fs::create_dir_all(&dir);
        let stamp = file_stamp(store::now_ms());
        let mut path = dir.join(format!("j2e-{stamp}.txt"));
        let mut n = 1;
        while path.exists() {
            n += 1;
            path = dir.join(format!("j2e-{stamp}-{n}.txt"));
        }
        match std::fs::write(&path, text) {
            Ok(()) => self.flash(format!("Exported → {}", path.display()), StatusKind::Ok),
            Err(e) => self.flash(format!("Export error: {e}"), StatusKind::Err),
        }
    }
}

/// Fingerprint of everything that changes the wrapped Live rows (cutoff, ids, speakers, states,
/// language, text). A cheap scan: no wrapping, no allocation.
fn live_stamp(lines: &[Line], cut: usize) -> u64 {
    fn eat(mut h: u64, bytes: &[u8]) -> u64 {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h
    }
    let mut h = eat(0xcbf29ce484222325, &(cut as u64).to_le_bytes());
    for l in lines {
        h = eat(h, &l.id.to_le_bytes());
        h = eat(h, &(l.speaker as u64).to_le_bytes());
        h = eat(h, &[l.state as u8]);
        h = eat(h, l.lang.as_bytes());
        h = eat(h, l.src.as_bytes());
        h = eat(h, l.en.as_bytes());
    }
    h
}

/// Narrow layout body: English when a translation exists, the spoken source whenever it does not
/// (pass-through, still translating, translation off, unavailable) — or when `s` asks for it.
fn narrow_body(l: &Line, src_view: bool) -> Vec<ratatui::text::Span<'static>> {
    let span = |text: String, style: ratatui::style::Style| ratatui::text::Span::styled(text, style);
    if src_view {
        return vec![span(l.src.clone(), theme::text())];
    }
    if l.state == LineState::Done && !l.en.is_empty() {
        return vec![span(l.en.clone(), theme::desc())];
    }
    let hint = match l.state {
        LineState::Translating => " (translating…)".to_string(),
        LineState::Untranslated => " (translation off · press t)".to_string(),
        LineState::Unavailable => format!(" ({})", l.en),
        _ => String::new(),
    };
    let mut v = vec![span(l.src.clone(), theme::text())];
    if !hint.is_empty() {
        v.push(span(hint, theme::dim()));
    }
    v
}

/// Wrap `spans` to `width` display columns, breaking at spaces where possible: a word is moved to
/// the next row whole, and only a token longer than a whole row is hard-broken (Japanese has no
/// spaces, so it still breaks per character as before).
fn wrap_cells(
    spans: Vec<ratatui::text::Span<'static>>,
    width: usize,
) -> Vec<Vec<(char, ratatui::style::Style)>> {
    use ratatui::style::Style;
    let mut cells: Vec<(char, Style)> = Vec::new();
    for sp in spans {
        let style = sp.style;
        for ch in sp.content.chars() {
            cells.push((ch, style));
        }
    }
    let mut out: Vec<Vec<(char, Style)>> = Vec::new();
    let mut cur: Vec<(char, Style)> = Vec::new();
    let mut used = 0usize;
    let mut i = 0usize;
    while i < cells.len() {
        let start = i;
        while i < cells.len() && cells[i].0 != ' ' {
            i += 1;
        }
        let word = &cells[start..i];
        let word_end = i;
        while i < cells.len() && cells[i].0 == ' ' {
            i += 1;
        }
        let gap = &cells[word_end..i];
        let ww = cells_width(word);
        // a Latin word that fits on a row of its own moves there whole; a CJK/no-space run can
        // break at any character, and an oversized token fills the current row before hard-breaking
        let breakable = word.iter().any(|c| c.0.width().unwrap_or(1) > 1);
        if used > 0 && used + ww > width && ww <= width && !breakable {
            out.push(std::mem::take(&mut cur));
            used = 0;
        }
        for c in word {
            let cw = c.0.width().unwrap_or(1);
            if used + cw > width && !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
                used = 0;
            }
            cur.push(*c);
            used += cw;
        }
        // the gap rides on the row it follows; at a row end it is dropped, not carried over
        let gw = cells_width(gap);
        if used + gw <= width {
            cur.extend_from_slice(gap);
            used += gw;
        }
    }
    if !cur.is_empty() || out.is_empty() {
        out.push(cur);
    }
    out
}

fn cells_width(c: &[(char, ratatui::style::Style)]) -> usize {
    c.iter().map(|(ch, _)| ch.width().unwrap_or(1)).sum()
}

fn push_cells(line: &mut Vec<ratatui::text::Span<'static>>, cells: &[(char, ratatui::style::Style)]) {
    let mut buf = String::new();
    let mut st = cells.first().map(|c| c.1).unwrap_or_else(|| theme::base());
    for &(ch, style) in cells {
        if style != st {
            if !buf.is_empty() {
                line.push(ratatui::text::Span::styled(std::mem::take(&mut buf), st));
            }
            st = style;
        }
        buf.push(ch);
    }
    if !buf.is_empty() {
        line.push(ratatui::text::Span::styled(buf, st));
    }
}

/// Group header above one speaker's block: a coloured bar + filled name badge.
fn speaker_header(id: usize) -> ratatui::text::Line<'static> {
    use ratatui::text::Span;
    let mut spans = vec![Span::styled("▌ ", theme::speaker_bar(id))];
    if id > 0 {
        spans.push(Span::styled(
            format!(" {} ", speaker::speaker_name(id)),
            theme::speaker_badge(id),
        ));
    } else {
        spans.push(Span::styled(" speaker unknown ", theme::dim()));
    }
    ratatui::text::Line::from(spans)
}

/// One full-width column with a coloured speaker gutter (no gutter for legacy tests/callers).
#[allow(dead_code)]
fn push_one_col(
    out: &mut Vec<ratatui::text::Line<'static>>,
    spans: Vec<ratatui::text::Span<'static>>,
    width: usize,
) {
    for cells in wrap_cells(spans, width) {
        let mut row: Vec<ratatui::text::Span<'static>> = Vec::new();
        push_cells(&mut row, &cells);
        out.push(ratatui::text::Line::from(row));
    }
}

fn push_one_col_gutter(
    out: &mut Vec<ratatui::text::Line<'static>>,
    bar: ratatui::style::Style,
    spans: Vec<ratatui::text::Span<'static>>,
    width: usize,
) {
    let inner = width.saturating_sub(2).max(1);
    for cells in wrap_cells(spans, inner) {
        let mut row: Vec<ratatui::text::Span<'static>> =
            vec![ratatui::text::Span::styled("▌ ", bar)];
        push_cells(&mut row, &cells);
        out.push(ratatui::text::Line::from(row));
    }
}

/// Two-column message with a coloured speaker gutter: left source and right output share the
/// same column tracks on every row, regardless of speaker-name length.
fn push_two_col_gutter(
    out: &mut Vec<ratatui::text::Line<'static>>,
    bar: ratatui::style::Style,
    left: Vec<ratatui::text::Span<'static>>,
    right: Vec<ratatui::text::Span<'static>>,
    lw: usize,
    rw: usize,
) {
    let inner = lw.saturating_sub(2).max(1);
    let lc = wrap_cells(left, inner);
    let rc = if right.is_empty() { Vec::new() } else { wrap_cells(right, rw) };
    let n = lc.len().max(rc.len()).max(1);
    for i in 0..n {
        let mut row: Vec<ratatui::text::Span<'static>> =
            vec![ratatui::text::Span::styled("▌ ", bar)];
        let l = lc.get(i).map(|v| v.as_slice()).unwrap_or(&[]);
        push_cells(&mut row, l);
        let pad = inner.saturating_sub(cells_width(l));
        if pad > 0 {
            row.push(ratatui::text::Span::styled(" ".repeat(pad), theme::base()));
        }
        row.push(ratatui::text::Span::styled(" │ ", theme::divider()));
        if let Some(r) = rc.get(i) {
            push_cells(&mut row, r);
        }
        out.push(ratatui::text::Line::from(row));
    }
}

fn spk_tag(speaker: usize) -> String {
    if speaker == 0 {
        String::new()
    } else {
        format!(" S{speaker}")
    }
}

/// Join word pieces. Japanese words concatenate; English inserts a space unless `join` says
/// otherwise. `continued` = more text precedes this group on the same sentence.
fn join_words(words: &[WordOut], lang: &str, continued: bool) -> String {
    if lang != "en" {
        return words.iter().map(|w| w.text.as_str()).collect();
    }
    let mut out = String::new();
    let mut space_before = continued;
    for w in words {
        if !w.join && space_before {
            out.push(' ');
        }
        out.push_str(&w.text);
        space_before = true;
    }
    out
}

/// App root. **Portable (green) mode**: when a `models\` folder sits next to the executable,
/// every asset (models, onnxruntime.dll, state.db, exports, lock) stays in that folder — copy the
/// folder anywhere and it runs. Otherwise `%LOCALAPPDATA%\J2E` is used (installed mode).
pub fn data_dir() -> std::path::PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if dir.join("models").is_dir() {
                return dir.to_path_buf();
            }
        }
    }
    std::env::var_os("LOCALAPPDATA")
        .map(|p| std::path::PathBuf::from(p).join("J2E"))
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

pub fn models_dir() -> std::path::PathBuf {
    data_dir().join("models")
}

pub fn find_ort_dll(bin: &std::path::Path) -> std::path::PathBuf {
    let p = bin.join("onnxruntime.dll");
    if p.exists() {
        return p;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let q = dir.join("onnxruntime.dll");
            if q.exists() {
                return q;
            }
        }
    }
    p
}

fn copy_to_clipboard(text: &str) -> Result<(), String> {
    use std::io::Write;
    let mut child = std::process::Command::new("clip")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take()
        && let Err(e) = stdin.write_all(text.as_bytes())
    {
        let _ = child.wait();
        return Err(e.to_string());
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("clip exited with {status}"));
    }
    Ok(())
}

fn file_stamp(ts_ms: i64) -> String {
    if let Some(t) = store::local_time(ts_ms) {
        return format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
        );
    }
    let secs = ts_ms.div_euclid(1000);
    let (h, m, s) = (secs.div_euclid(3600).rem_euclid(24), secs.div_euclid(60).rem_euclid(60), secs.rem_euclid(60));
    let days = secs.div_euclid(86400);
    let (y, mo, d) = civil_from_days(days);
    format!("{y:04}{mo:02}{d:02}-{h:02}{m:02}{s:02}")
}

/// Howard Hinnant's civil-from-days (UTC).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ---------------------------------------------------------------------------------------------
// key handling

fn handle_key(app: &mut App, key: KeyEvent) -> bool {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Char('c') => {
                app.quit = true;
                return false;
            }
            _ => return true,
        }
    }
    if app.filter_typing {
        match key.code {
            KeyCode::Enter => {
                app.filter_typing = false;
                let f = app.hist_filter.clone();
                app.hist_filter = f.filter(|s| !s.trim().is_empty());
                app.hist_sel = 0;
                app.hist_scroll = 0;
                app.load_history();
            }
            KeyCode::Esc => {
                app.filter_typing = false;
                app.hist_filter = None;
                app.hist_sel = 0;
                app.load_history();
            }
            KeyCode::Backspace => {
                if let Some(f) = &mut app.hist_filter {
                    f.pop();
                }
            }
            KeyCode::Char(c) => {
                app.hist_filter.get_or_insert_with(String::new).push(c);
            }
            _ => {}
        }
        return true;
    }
    if app.show_help {
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q')) {
            app.show_help = false;
        }
        return true;
    }
    match key.code {
        KeyCode::Char('q') => {
            app.quit = true;
            return false;
        }
        KeyCode::Char('?') => app.show_help = true,
        KeyCode::Tab => {
            app.tab = Tab::from_idx((app.tab as usize + 1) % TAB_LABELS.len());
            if app.tab == Tab::History {
                app.load_history();
            }
        }
        KeyCode::BackTab => {
            app.tab = Tab::from_idx((app.tab as usize + 2) % TAB_LABELS.len());
            if app.tab == Tab::History {
                app.load_history();
            }
        }
        KeyCode::Char(c @ '1'..='3') => {
            app.tab = Tab::from_idx(c as usize - '1' as usize);
            if app.tab == Tab::History {
                app.load_history();
            }
        }
        KeyCode::Char(' ') => app.toggle_listen(),
        KeyCode::Char('t') => {
            app.trans_on = !app.trans_on;
            let v = if app.trans_on { "on" } else { "off" };
            app.save_setting("translate", v);
            app.live_en.clear();
            app.live_err = false;
            app.live_sent.clear();
            app.live_pending = false;
            app.live_rev = app.live_rev.wrapping_add(1);
            app.pump_preview();
            app.flash(
                match app.trans_on {
                    true => "Translation ON (direction follows mode)",
                    false => "Translation OFF (press t to translate again)",
                },
                StatusKind::Info,
            );
        }
        KeyCode::Char('l') => app.cycle_output_mode(),
        KeyCode::Char('b') => {
            app.beam = if app.beam == 4 { 1 } else { 4 };
            app.save_setting("beam", &app.beam.to_string());
            app.flash(format!("Beam → {} (applies to new lines)", app.beam), StatusKind::Info);
        }
        KeyCode::Char('s') => {
            app.src_view = !app.src_view;
            app.flash(
                if app.src_view {
                    "Source view ON — narrow Live shows the spoken text"
                } else {
                    "Source view OFF — narrow Live shows the output"
                },
                StatusKind::Info,
            );
        }
        KeyCode::Char('y') => match app.tab {
            Tab::History => {
                if let Some(r) = app.history.get(app.hist_sel).cloned() {
                    let t = format!("{}\n{}", r.src, r.en);
                    app.copy(&t);
                } else {
                    app.flash("No history", StatusKind::Warn);
                }
            }
            _ => {
                let t = app.transcript_text();
                app.copy(&t);
            }
        },
        KeyCode::Char('E') => match app.tab {
            Tab::History => {
                let t = app.history_text();
                app.export(&t);
            }
            _ => {
                let t = app.transcript_text();
                app.export(&t);
            }
        },
        KeyCode::Char('c') => {
            if app.tab == Tab::Live {
                app.request_clear();
            }
        }
        KeyCode::Char('j') | KeyCode::Down => match app.tab {
            Tab::Live => app.scroll_rows(1),
            Tab::History => {
                if !app.history.is_empty() {
                    app.hist_sel = (app.hist_sel + 1).min(app.history.len() - 1);
                }
            }
            Tab::Settings => app.settings_sel = (app.settings_sel + 1).min(SETTINGS_ROWS - 1),
        },
        KeyCode::Char('k') | KeyCode::Up => match app.tab {
            Tab::Live => app.scroll_rows(-1),
            Tab::History => app.hist_sel = app.hist_sel.saturating_sub(1),
            Tab::Settings => app.settings_sel = app.settings_sel.saturating_sub(1),
        },
        KeyCode::PageDown => match app.tab {
            Tab::Live => {
                let page = app.view_rows.get().max(1) as isize;
                app.scroll_rows(page);
            }
            Tab::History => {
                if !app.history.is_empty() {
                    app.hist_sel = (app.hist_sel + 10).min(app.history.len() - 1);
                }
            }
            _ => {}
        },
        KeyCode::PageUp => match app.tab {
            Tab::Live => {
                let page = app.view_rows.get().max(1) as isize;
                app.scroll_rows(-page);
            }
            Tab::History => app.hist_sel = app.hist_sel.saturating_sub(10),
            _ => {}
        },
        KeyCode::Char('g') | KeyCode::Home => match app.tab {
            Tab::Live => app.scroll_home(),
            Tab::History => app.hist_sel = 0,
            _ => {}
        },
        KeyCode::Char('G') | KeyCode::End => match app.tab {
            Tab::Live => app.scroll_end(),
            Tab::History => {
                app.hist_sel = app.history.len().saturating_sub(1);
            }
            _ => {}
        },
        KeyCode::Char('/') => {
            if app.tab == Tab::History {
                app.hist_filter = Some(String::new());
                app.filter_typing = true;
            }
        }
        KeyCode::Enter if app.tab == Tab::Settings => {
            cycle_setting(app, app.settings_sel);
        }
        KeyCode::Left | KeyCode::Right => {
            if app.tab == Tab::Settings {
                cycle_setting(app, app.settings_sel);
            }
        }
        KeyCode::Char('r') => {
            if app.tab == Tab::Settings {
                app.flash("Using WASAPI loopback on the default output endpoint", StatusKind::Info);
            }
        }
        _ => {}
    }
    true
}

fn cycle_setting(app: &mut App, idx: usize) {
    match idx {
        0 => {
            app.trans_on = !app.trans_on;
            let v = if app.trans_on { "on" } else { "off" };
            app.save_setting("translate", v);
            app.live_en.clear();
            app.live_err = false;
            app.live_sent.clear();
            app.live_pending = false;
            app.live_rev = app.live_rev.wrapping_add(1);
            app.pump_preview();
            app.flash(format!("Translation {v} (direction follows mode)"), StatusKind::Info);
        }
        1 => app.cycle_output_mode(),
        3 => {
            app.beam = if app.beam == 4 { 1 } else { 4 };
            app.save_setting("beam", &app.beam.to_string());
            app.flash(format!("Beam {}", app.beam), StatusKind::Info);
        }
        _ => {}
    }
}

pub fn handle_mouse(app: &mut App, ev: MouseEvent) {
    match ev.kind {
        MouseEventKind::Moved => {
            app.hover_target = app.hit_at(ev.column, ev.row);
        }
        MouseEventKind::Down(MouseButton::Left) => {
            let hit = app.hit_at(ev.column, ev.row);
            app.hover_target = hit;
            match hit {
                Some(HitTarget::HelpToggle) => {
                    app.show_help = true;
                    app.hover_target = None;
                }
                Some(HitTarget::Tab(tab)) => {
                    app.tab = tab;
                    if tab == Tab::History {
                        app.load_history();
                    }
                }
                Some(HitTarget::HistRow(i)) => {
                    app.hist_sel = i;
                }
                Some(HitTarget::Setting(i)) => {
                    app.settings_sel = i;
                    cycle_setting(app, i);
                }
                Some(HitTarget::Line(_)) => {}
                None => {}
            }
        }
        MouseEventKind::ScrollDown => match app.tab {
            Tab::Live => app.scroll_rows(1),
            Tab::History => {
                if !app.history.is_empty() {
                    app.hist_sel = (app.hist_sel + 1).min(app.history.len() - 1);
                }
            }
            _ => {}
        },
        MouseEventKind::ScrollUp => match app.tab {
            Tab::Live => app.scroll_rows(-1),
            Tab::History => app.hist_sel = app.hist_sel.saturating_sub(1),
            _ => {}
        },
        _ => {}
    }
}

fn handle_paste(app: &mut App, text: &str) {
    if !app.filter_typing {
        return;
    }
    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
    app.hist_filter.get_or_insert_with(String::new).push_str(&clean);
}

fn tick(app: &mut App) -> bool {
    app.frame = app.frame.wrapping_add(1);
    let mut changed = app.drain_msgs();
    // a draft that has been stable past the throttle window still gets its preview
    app.pump_preview();
    if app.last_level.elapsed() > Duration::from_millis(250) {
        if app.level > 0.0 || app.level_smooth > 0.0 {
            changed = true;
        }
        app.level *= 0.8;
    }
    app.level_smooth = app.level_smooth * 0.65 + app.level * 0.35;
    // stall diagnostics: while listening the workers send a level sample every ~0.3 s
    if app.listening {
        let idle = app.last_bg.elapsed();
        if idle > Duration::from_secs(4) && !app.stall_warned {
            app.stall_warned = true;
            changed = true;
            app.flash(
                format!(
                    "No updates from the audio/ASR workers for {} s — click the console and press Esc if selection mode froze it",
                    idle.as_secs()
                ),
                StatusKind::Warn,
            );
        }
        if app.last_hb.elapsed() > Duration::from_secs(2) {
            app.last_hb = Instant::now();
            let p = data_dir().join("heartbeat.txt");
            let hb = format!(
                "ui_ms={} lines={} listening=true
",
                store::now_ms(),
                app.vis_lines().len()
            );
            let _ = std::fs::write(p, hb);
        }
    }
    changed
}

const TICK_MS: i64 = 60;

/// Longest the quit path waits for the capture thread once its drain deadline has passed. Past it
/// the thread is detached: exit must never hang on a wedged audio device.
const QUIT_JOIN_GRACE: Duration = Duration::from_millis(500);

/// One preview request per this window at most (the open draft is re-decoded several times a
/// second; the preview must not crowd out the committed-line translations).
const LIVE_THROTTLE: Duration = Duration::from_millis(450);

/// Bounded capture → ASR queue depth (~5 s of 320 ms chunks). Capture enqueues non-blockingly and
/// reports overload; the UI never blocks on it; the worker just drains in order.
const ASR_QUEUE: usize = 16;

fn run(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> std::io::Result<()> {
    let mut last_draw = Instant::now() - Duration::from_secs(2);
    let mut force_draw = true;
    loop {
        force_draw |= tick(app);
        let frame_ms = if app.is_animating() { TICK_MS as u64 } else { 1000 };
        if force_draw || last_draw.elapsed() >= Duration::from_millis(frame_ms) {
            terminal.draw(|f| ui::draw(f, app))?;
            last_draw = Instant::now();
            force_draw = false;
        }
        if app.quit {
            break;
        }
        if event::poll(Duration::from_millis(40))? {
            force_draw = true;
            match event::read()? {
                Event::Key(key) => {
                    if key.kind == KeyEventKind::Press {
                        app.hover_target = None;
                        if !handle_key(app, key) {
                            break;
                        }
                    }
                }
                Event::Mouse(m) => handle_mouse(app, m),
                Event::Paste(s) => handle_paste(app, &s),
                _ => {}
            }
        }
    }
    // quit: stop the session and drain its final ASR events (tail commit + Stopped) before exit
    app.shutdown();
    Ok(())
}

/// Panic diagnostics: append the panic + backtrace to `<data_dir>/panic.log` (a panic in a
/// worker thread or the UI must leave a trace even though the terminal is in raw mode).
fn install_panic_log() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let mut msg = format!("\n=== panic at {} ===\n{info}\n", store::now_ms());
        msg.push_str(&format!("thread: {}\n", std::thread::current().name().unwrap_or("?")));
        msg.push_str(&format!("backtrace:\n{}\n", std::backtrace::Backtrace::force_capture()));
        let path = data_dir().join("panic.log");
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            use std::io::Write;
            let _ = f.write_all(msg.as_bytes());
        }
        default(info);
    }));
}

/// Turn off Windows console QuickEdit mode so clicking inside the window cannot pause output writes
/// (which looks exactly like a frozen TUI).
fn disable_quick_edit() {
    use windows::Win32::System::Console::{
        CONSOLE_MODE, ENABLE_EXTENDED_FLAGS, ENABLE_QUICK_EDIT_MODE, GetConsoleMode, GetStdHandle,
        STD_INPUT_HANDLE, SetConsoleMode,
    };
    unsafe {
        if let Ok(h) = GetStdHandle(STD_INPUT_HANDLE) {
            let mut mode = CONSOLE_MODE(0);
            if GetConsoleMode(h, &mut mode).is_ok() {
                let m = (mode.0 & !ENABLE_QUICK_EDIT_MODE.0) | ENABLE_EXTENDED_FLAGS.0;
                let _ = SetConsoleMode(h, CONSOLE_MODE(m));
            }
        }
    }
}

/// Single-instance lock at `%LOCALAPPDATA%\J2E\lock`.
fn acquire_lock() -> std::io::Result<std::fs::File> {
    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join("lock"))?;
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(std::fs::TryLockError::WouldBlock) => Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "another j2e instance is already running",
        )),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

fn tui() -> std::io::Result<()> {
    let _lock = acquire_lock()?;
    disable_quick_edit();
    let mut terminal = ratatui::init();
    let mut app = App::new();
    let _ = execute!(std::io::stdout(), EnableMouseCapture);
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run(&mut terminal, &mut app)
    }));
    let _ = execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    match res {
        Ok(r) => r,
        Err(_) => Err(std::io::Error::other("panic — see panic.log next to the exe")),
    }
}

fn main() {
    install_panic_log();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let needs_assets = !matches!(args.first().map(String::as_str), Some("-h" | "--help" | "help"));
    if needs_assets && let Err(e) = bundle::ensure_assets(&data_dir()) {
        eprintln!("J2E assets: {e}");
        std::process::exit(1);
    }
    if args.is_empty()
        && let Err(e) = bundle::install_start_menu(&data_dir())
    {
        eprintln!("Start Menu shortcut: {e}");
    }
    let result: Result<(), String> = match args.first().map(String::as_str) {
        None => match tui() {
            Ok(()) => Ok(()),
            Err(e) => Err(format!("tui: {e}")),
        },
        Some("mt") => cmd_mt(&args[1..]),
        Some("tok") => cmd_tok(&args[1..]),
        Some("listen-file") => cmd_listen_file(&args[1..]),
        Some("listen") => cmd_listen_cli(&args[1..]),
        Some("vol") => cmd_vol(&args[1..]),
        Some("spk") => cmd_spk(&args[1..]),
        Some("-h") | Some("--help") | Some("help") => {
            println!(
                "j2e — live Japanese ↔ English captions and translation from Windows audio (loopback)\n\n\
                 USAGE:\n  \
                 j2e                 open the TUI\n  \
                 j2e mt [ja|en] <text>  translate one sentence (default ja→en; en→ja with `en`)\n  \
                 j2e tok [ja|en] <text>  print source token ids (tokenizer self-test)\n  \
                 j2e listen-file <wav> [ja|en]  run LID→ASR→MT over a 16 kHz mono WAV\n  \
                 j2e listen <secs> [ja-en|en-ja]  timed live loopback smoke test (mode)\n  \
                 j2e vol [0-100] [mute|unmute]  endpoint volume diagnostics\n  \
                 j2e --help          this text\n\n\
                 Data: %LOCALAPPDATA%\\J2E\\ (models, bin, exports, state.db)"
            );
            Ok(())
        }
        Some(other) => Err(format!("unknown command: {other} (try: j2e --help)")),
    };
    if let Err(e) = result {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

/// Endpoint volume control (diagnostics): `j2e vol` prints; `j2e vol <0-100> [mute|unmute]` sets.
/// Speaker-clustering calibration: `j2e spk <file.wav>...` prints each file's cluster.
/// Speaker-model calibration: `j2e spk <file.wav>...` prints similarity + assigned speaker.
fn cmd_spk(args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        return Err("spk <file.wav>...".into());
    }
    let model = speaker::load_default().map_err(|e| format!("speaker model: {e}"))?;
    let mut tr = speaker::Tracker::new();
    for p in args {
        let b = std::fs::read(p).map_err(|e| format!("{p}: {e}"))?;
        let (sr, pcm) = wav16_mono(&b)?;
        if sr != 16_000 {
            return Err(format!("{p}: need 16 kHz mono WAV, got {sr} Hz"));
        }
        let t0 = Instant::now();
        match model.embed(&pcm) {
            Some(v) => {
                let best = tr.best(&v);
                let (id, sim) = tr.assign(&v);
                println!(
                    "{} → Speaker {}{}  [{} ms]",
                    p,
                    id,
                    match best {
                        Some(b) => format!(" (best sim {b:.3}, assigned {sim:.3})"),
                        None => " (first cluster)".to_string(),
                    },
                    t0.elapsed().as_millis()
                );
            }
            None => println!("{p} → (too short / too quiet)"),
        }
    }
    Ok(())
}

fn cmd_vol(args: &[String]) -> Result<(), String> {
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender};
    use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoInitializeEx, COINIT_MULTITHREADED};
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("enumerator: {e}"))?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole).map_err(|e| e.to_string())?;
        let v: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).map_err(|e| e.to_string())?;
        let mute0 = v.GetMute().map_err(|e| e.to_string())?.as_bool();
        let s0 = v.GetMasterVolumeLevelScalar().map_err(|e| e.to_string())?;
        println!("volume {:.0}% mute={}", s0 * 100.0, mute0);
        if let Some(a) = args.first() {
            let pct: f32 = a.parse().map_err(|_| "volume 0-100")?;
            v.SetMasterVolumeLevelScalar((pct / 100.0).clamp(0.0, 1.0), std::ptr::null())
                .map_err(|e| e.to_string())?;
            if let Some(m) = args.get(1) {
                let want = match m.as_str() { "mute" => true, "unmute" => false, _ => return Err("mute|unmute".into()) };
                v.SetMute(want, std::ptr::null()).map_err(|e| e.to_string())?;
            }
            let s1 = v.GetMasterVolumeLevelScalar().map_err(|e| e.to_string())?;
            let m1 = v.GetMute().map_err(|e| e.to_string())?.as_bool();
            println!("→ volume {:.0}% mute={}", s1 * 100.0, m1);
        }
    }
    Ok(())
}

/// Smoke test of the live path without the TUI: loopback → ASR worker → MT, printed to stdout.
fn cmd_listen_cli(args: &[String]) -> Result<(), String> {
    let secs: u64 = args.first().and_then(|s| s.parse().ok()).unwrap_or(10);
    let out_mode = match args.get(1).map(String::as_str) {
        None | Some("ja-en") | Some("en") => OutputMode::JaEn,
        Some("en-ja") | Some("ja") => OutputMode::EnJa,
        _ => return Err("listen <secs> [ja-en|en-ja]".into()),
    };
    let dir = models_dir();
    let (bg_tx, bg_rx) = channel::<BgMsg>();
    let (asr_tx, asr_rx) = sync_channel::<asr::AsrMsg>(ASR_QUEUE);
    let (mt, mt_rx) = mt::mt_channel();
    asr::spawn(dir.clone(), 8, asr_rx, bg_tx.clone());
    let mt_tx_bg = bg_tx.clone();
    let mt_models = dir.clone();
    let dll = find_ort_dll(&data_dir().join("bin"));
    std::thread::spawn(move || mt::worker(mt_models, dll, 4, out_mode.primary_dir(), mt_rx, mt_tx_bg));
    let epoch = 1;
    let start = asr::AsrMsg::Start { beam: 4, start_lang: "ja".into(), epoch };
    let (mut cap, desc) = audio::start_loopback(asr_tx, bg_tx, start).map_err(|e| match e {
        audio::StartError::NotQueued(m) | audio::StartError::Device(m) => m,
    })?;
    println!("capture: {desc}");
    let t0 = Instant::now();
    let elapsed = || t0.elapsed().as_secs_f32();
    let mut stop_requested = false;
    let mut stopped = false;
    let mut drain_until = t0 + Duration::from_secs(secs);
    let mut max_level = 0f32;
    let mut live_commits = 0;
    let mut commits = 0;
    let mut draft = false;
    let mut pending_mt = 0;
    let mut mt_available = true;
    loop {
        if stopped && pending_mt == 0 {
            break;
        }
        if Instant::now() >= drain_until {
            if stop_requested || stopped {
                break;
            }
            println!("[{:.2}s stop requested]", elapsed());
            cap.request_stop();
            stop_requested = true;
            drain_until = Instant::now() + Duration::from_secs(6);
        }
        match bg_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(BgMsg::Status(s)) => println!("[{:.2}s {s}]", elapsed()),
            Ok(BgMsg::Fatal(e)) => {
                cap.halt_within(Duration::from_millis(500));
                return Err(e);
            }
            Ok(BgMsg::Asr(AsrUi::Partial { live, lang, .. })) => {
                if !draft && !live.is_empty() {
                    println!("[{:.2}s draft {lang}: {} chars]", elapsed(), live.chars().count());
                }
                draft = !live.is_empty();
            }
            Ok(BgMsg::Asr(AsrUi::Commit { words, speaker, lang })) => {
                let text = join_words(&words, &lang, false);
                if text.trim().is_empty() {
                    continue;
                }
                draft = false;
                commits += 1;
                live_commits += usize::from(!stop_requested);
                let from = words.first().map_or(0.0, |w| w.start);
                let to = words.last().map_or(0.0, |w| w.end);
                println!("[{:.2}s commit #{commits} {lang} {from:.2}–{to:.2}s{}] {text}", elapsed(), spk_tag(speaker));
                if let Some(dir) = out_mode.dir_for(&lang)
                    && mt_available
                {
                    match mt.send(mt::MtReq::Translate { id: commits, rev: 0, epoch, text, beam: 4, dir }) {
                        Ok(None) => pending_mt += 1,
                        Ok(Some(req)) => println!("[MT skipped #{}: backlog]", req.id()),
                        Err(()) => mt_available = false,
                    }
                } else if out_mode.dir_for(&lang).is_none() {
                    println!("[{} passthrough #{commits}]", out_mode.title());
                }
            }
            Ok(BgMsg::Translation { id, result, ms, .. }) => {
                pending_mt -= 1;
                match result {
                    Ok(en) => println!("[{:.2}s {} #{id}, {ms} ms] {en}", elapsed(), out_mode.title()),
                    Err(e) => println!("[MT #{id} error: {e}]"),
                }
            }
            Ok(BgMsg::MtStatus(Err(e)) | BgMsg::MtDown(e)) => {
                println!("[MT unavailable: {e}]");
                mt_available = false;
                pending_mt = 0;
            }
            Ok(BgMsg::Asr(AsrUi::Lang { lang, guess, p, sure, reset, .. })) => {
                println!("[{:.2}s lang: {lang} (lid {guess} {:.0}%) sure={sure} reset={reset}]", elapsed(), p * 100.0);
                draft &= !reset;
            }
            Ok(BgMsg::Asr(AsrUi::Stopped { .. })) => {
                stopped = true;
                drain_until = Instant::now() + Duration::from_secs(6);
            }
            Ok(BgMsg::Level(v)) => max_level = max_level.max(v),
            Ok(_) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    cap.halt_within(Duration::from_millis(500));
    println!("{live_commits} commits before Stop, {} during shutdown; peak {:.0} dBFS", commits as usize - live_commits, max_level * 60.0 - 60.0);
    if !stopped {
        return Err("Timed out waiting for ASR to stop".into());
    }
    if pending_mt != 0 {
        return Err(format!("Timed out waiting for {pending_mt} translations"));
    }
    Ok(())
}

fn cmd_mt(args: &[String]) -> Result<(), String> {
    let (dir, rest): (mt::Dir, &[String]) = match args.first().map(String::as_str) {
        Some("en") => (mt::Dir::EnJa, &args[1..]),
        Some("ja") => (mt::Dir::JaEn, &args[1..]),
        _ => (mt::Dir::JaEn, args),
    };
    let text = rest.join(" ");
    let model = match dir {
        mt::Dir::JaEn => "zeropoint-mt-ja-en-0.06b",
        mt::Dir::EnJa => "zeropoint-mt-en-ja-0.06b",
    };
    let path = models_dir().join(model);
    let dll = find_ort_dll(&data_dir().join("bin"));
    let mt = mt::Mt::load(&path, &dll, 4)?;
    let t0 = Instant::now();
    let out = mt.translate(&text, 4)?;
    println!("[{}] {out}\n[{} ms]", dir.name(), t0.elapsed().as_millis());
    Ok(())
}

fn cmd_tok(args: &[String]) -> Result<(), String> {
    let (dir, rest): (&str, &[String]) = match args.first().map(String::as_str) {
        Some("en") => ("zeropoint-mt-en-ja-0.06b", &args[1..]),
        _ => ("zeropoint-mt-ja-en-0.06b", args),
    };
    let text = rest.join(" ");
    let path = models_dir().join(dir);
    let tok = mt::Tok::load(&path.join("tokenizer_src.json"))?;
    let ids = tok.encode(&text, 384, 3);
    println!("{}", ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(" "));
    Ok(())
}

/// Feed a 16 kHz mono WAV through the live pipeline (tinylid → tinyasr → MT) without audio capture.
/// P0 gate: measures RTF and checks that LID, sessions and translation agree with the live path.
fn cmd_listen_file(args: &[String]) -> Result<(), String> {
    let path = args.first().ok_or("listen-file <wav> [ja|en]")?;
    let forced = args.get(1).map(|s| s.as_str());
    let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let (sr, pcm) = wav16_mono(&bytes)?;
    if sr != 16_000 {
        return Err(format!("{path}: need 16 kHz mono WAV, got {sr} Hz"));
    }
    let dir = models_dir();
    let vad = dir.join("silero_vad.onnx");
    let vad_bytes = std::fs::read(&vad).map_err(|e| format!("vad: {e}"))?;
    let mut ja = tinyasr::Models::load_file(dir.join("ja.tzf"), &vad).map_err(|e| e.to_string())?;
    let mut en =
        tinyasr::Models::load_file(dir.join("en-es-it-pt.tzf"), &vad).map_err(|e| e.to_string())?;
    ja.set_threads(8);
    en.set_threads(8);
    let t0 = Instant::now();
    let lang = match forced {
        Some(l) => l.to_string(),
        None => {
            let mut lidm =
                tinyasr::lid::Model::from_file(dir.join("tinylid.bin")).map_err(|e| e.to_string())?;
            lidm.set_vad(&vad_bytes).map_err(|e| e.to_string())?;
            lidm.set_threads(8);
            let t1 = Instant::now();
            let r = lidm.detect(&pcm, &["ja", "en"]);
            match r {
                Some((l, p)) => {
                    println!("lid: {l} ({:.0}%) in {} ms", p * 100.0, t1.elapsed().as_millis());
                    l
                }
                None => "ja".to_string(),
            }
        }
    };
    let (model, lang) = if lang == "en" { (&en, "en") } else { (&ja, "ja") };
    let t_clock = Instant::now();
    let clock = move || t_clock.elapsed().as_secs_f64();
    let mut s = tinyasr::Session::new(
        model,
        lang,
        tinyasr::Options {
            beam: std::env::var("J2E_BEAM").ok().and_then(|v| v.parse().ok()).unwrap_or(4),
            low_cpu: std::env::var("J2E_LOWCPU").is_ok(),
            clock: Some(Box::new(clock)),
            ..Default::default()
        },
    )
    .map_err(|e| e)?;
    let mut commits: Vec<String> = Vec::new();
    let mut nev = [0usize; 4];
    for chunk in pcm[..pcm.len().min(26 * 16000)].chunks(5120) {
        for ev in s.push(chunk) {
            match &ev {
                tinyasr::Event::Commit(_) => nev[0] += 1,
                tinyasr::Event::Partial { .. } => nev[1] += 1,
                tinyasr::Event::Eou { .. } => nev[2] += 1,
                tinyasr::Event::Replace(_) => nev[3] += 1,
            }
            if let tinyasr::Event::Commit(w) = ev {
                if std::env::var("J2E_DEBUG").is_ok() {
                    eprintln!("commit: {:?}", w.iter().map(|x| (x.text.clone(), x.join)).collect::<Vec<_>>());
                }
                let mut t = String::new();
                for x in &w {
                    if lang == "en" && !x.join && !t.is_empty() {
                        t.push(' ');
                    }
                    t.push_str(&x.text);
                }
                commits.push(t);
            }
        }
    }
    for ev in s.finish() {
        if let tinyasr::Event::Commit(w) = ev {
            commits.push(w.iter().map(|x| x.text.clone()).collect());
        }
    }
    if std::env::var("J2E_DEBUG").is_ok() {
        eprintln!("events commit/partial/eou/replace = {:?}", nev);
    }
    let dt = t0.elapsed().as_secs_f32();
    let secs = pcm.len() as f32 / 16000.0;
    let text = commits.join(" ");
    println!("asr[{lang}]: {text}");
    println!("audio {secs:.1} s · wall {dt:.2} s · RTF {:.3} · {:.0}× realtime", dt / secs, secs / dt.max(1e-3));
    if lang == "ja" && !text.is_empty() {
        let mt = mt::Mt::load(
            &models_dir().join("zeropoint-mt-ja-en-0.06b"),
            &find_ort_dll(&data_dir().join("bin")),
            4,
        )?;
        let t1 = Instant::now();
        let en = mt.translate(&text, 4)?;
        println!("mt: {en}  [{} ms]", t1.elapsed().as_millis());
    }
    Ok(())
}

/// Minimal RIFF/WAVE reader: 16-bit PCM mono (data chunk may follow LIST chunks).
fn wav16_mono(bytes: &[u8]) -> Result<(u32, Vec<f32>), String> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".into());
    }
    let mut pos = 12usize;
    let mut sr = 0u32;
    let mut ch = 0u16;
    let mut bits = 0u16;
    let mut out = Vec::new();
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([bytes[pos + 4], bytes[pos + 5], bytes[pos + 6], bytes[pos + 7]]) as usize;
        let body = pos + 8;
        match id {
            b"fmt " => {
                if size >= 16 && body + 16 <= bytes.len() {
                    let tag = u16::from_le_bytes([bytes[body], bytes[body + 1]]);
                    ch = u16::from_le_bytes([bytes[body + 2], bytes[body + 3]]);
                    sr = u32::from_le_bytes([bytes[body + 4], bytes[body + 5], bytes[body + 6], bytes[body + 7]]);
                    bits = u16::from_le_bytes([bytes[body + 14], bytes[body + 15]]);
                    if tag != 1 && tag != 0xFFFE {
                        return Err(format!("unsupported wav format tag {tag}"));
                    }
                }
            }
            b"data" => {
                let end = (body + size).min(bytes.len());
                if bits == 16 {
                    for c in bytes[body..end].chunks_exact(2) {
                        out.push(i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0);
                    }
                } else if bits == 32 {
                    for c in bytes[body..end].chunks_exact(4) {
                        out.push(f32::from_le_bytes([c[0], c[1], c[2], c[3]]));
                    }
                } else {
                    return Err(format!("unsupported wav bits {bits}"));
                }
                if ch > 1 {
                    let ch = ch as usize;
                    let mono: Vec<f32> = out.chunks_exact(ch).map(|f| f.iter().sum::<f32>() / ch as f32).collect();
                    out = mono;
                }
            }
            _ => {}
        }
        pos = body + size + (size & 1);
    }
    Ok((sr, out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn output_mode_toggles_between_english_and_japanese() {
        let (mut app, _mt) = App::new_test();
        let (tx, _rx) = sync_channel(1);
        app.asr_tx = tx;
        app.listening = true;
        app.epoch = 7;
        app.cur_lang = "ja".into();

        let key = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE);
        handle_key(&mut app, key);
        assert_eq!(app.out_mode, OutputMode::EnJa);
        assert!(app.status.contains("EN→JA"));
        assert!(app.listening, "output mode changes never stop capture");
        handle_key(&mut app, key);
        assert_eq!(app.out_mode, OutputMode::JaEn);
        assert!(app.status.contains("JA→EN"));

        // Settings row 1 is the same two-state control and is clickable.
        app.tab = Tab::Settings;
        assert_eq!(app.settings_sel, 0);
        snap(&app, 100, 24);
        let hit = app.hit_regions.borrow().iter().find(|h| h.target == HitTarget::Setting(1))
            .copied().expect("the output mode row should be clickable when not selected");
        handle_mouse(&mut app, MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hit.x,
            row: hit.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.out_mode, OutputMode::EnJa);
    }

    /// Japanese output: JA passes through untouched, EN is translated by the en→ja model, and
    /// the live preview follows the draft's own language.
    #[test]
    fn japanese_output_mode_translates_only_english_and_previews_english_drafts() {
        let (mut app, mt_rx) = App::new_test();
        app.out_mode = OutputMode::EnJa;
        app.trans_on = true;
        app.listening = true;
        app.cur_lang = "en".into();
        app.live_at = Instant::now() - Duration::from_secs(1);
        let w = |t: &str| WordOut { text: t.into(), join: true, start: 0.0, end: 0.5 };

        app.on_asr(AsrUi::Commit {
            words: vec![w("これは日本語です。")],
            speaker: 1,
            lang: "ja".into(),
        });
        assert_eq!(app.lines[0].state, LineState::Source, "Japanese passes through in JA output mode");
        assert!(mt_rx.try_recv().is_err(), "a Japanese line needs no translation");

        app.on_asr(AsrUi::Commit {
            words: vec![w("This is English.")],
            speaker: 1,
            lang: "en".into(),
        });
        assert_eq!(app.lines[1].state, LineState::Translating);
        match mt_rx.try_recv() {
            Ok(mt::MtReq::Translate { id, dir, beam, .. }) => {
                assert_eq!(id, 2);
                assert_eq!(dir, mt::Dir::EnJa);
                assert_eq!(beam, 4);
            }
            _ => panic!("an English line must be translated en→ja in Japanese output mode"),
        }

        app.on_asr(AsrUi::Partial {
            open: vec![w("Good morning")],
            tail: vec![],
            live: "Good morning".into(),
            lang: "en".into(),
        });
        match mt_rx.try_recv() {
            Ok(mt::MtReq::Translate { id, dir, beam, .. }) => {
                assert_eq!(id, 0);
                assert_eq!(dir, mt::Dir::EnJa);
                assert_eq!(beam, 1);
            }
            _ => panic!("an English draft must preview en→ja in Japanese output mode"),
        }
        let out = snap(&app, 120, 32);
        assert!(out.contains("output · JA"));
        assert!(out.contains("output JA (mode EN→JA)"));
    }

    fn snap(app: &App, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| ui::draw(f, app)).unwrap();
        let buf = term.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..h {
            for x in 0..w {
                out.push_str(buf.cell((x, y)).map(|c| c.symbol()).unwrap_or(" "));
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn snapshot_tabs() {
        let (mut app, _mt_rx) = App::new_test();
        app.lines.push(Line {
            id: 1,
            db_id: None,
            lang: "ja".into(),
            p: 0.94,
            speaker: 1,
            src: "今日はいい天気なので、公園を散歩しましょう。".into(),
            en: "It's nice today, so let's take a walk in the park.".into(),
            t0: 1.2,
            state: LineState::Done,
        });
        app.lines.push(Line {
            id: 2,
            db_id: None,
            lang: "ja".into(),
            p: 0.95,
            speaker: 2,
            src: "明日の会議は三時からです。".into(),
            en: "Tomorrow's meeting starts at three.".into(),
            t0: 3.4,
            state: LineState::Done,
        });
        app.last_speaker = 2;
        app.partial = "明日は".into();
        app.live_src = "明日は".into();
        app.live_en = "Tomorrow".into();
        app.listening = true;
        app.started_at = Some(Instant::now());
        for t in [Tab::Live, Tab::History, Tab::Settings] {
            app.tab = t;
            println!("\n=== {:?} ===\n{}", t, snap(&app, 100, 26));
        }
        app.show_help = true;
        println!("\n=== HELP ===\n{}", snap(&app, 100, 26));
    }

    #[test]
    fn footer_has_clickable_keys_cheatsheet() {
        let (mut app, _rx) = App::new_test();
        app.status = "Some persistent status".into();
        let out = snap(&app, 104, 28);
        assert!(out.contains("? keys"), "footer cheatsheet affordance visible");
        let hit = app
            .hit_regions
            .borrow()
            .iter()
            .find(|r| matches!(r.target, HitTarget::HelpToggle))
            .copied()
            .expect("help toggle hit");
        let ev = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hit.x + 1,
            row: hit.y,
            modifiers: KeyModifiers::empty(),
        };
        handle_mouse(&mut app, ev);
        assert!(app.show_help);
        let help = snap(&app, 104, 28);
        assert!(help.contains("HELP"));
    }

    #[test]
    fn history_rows_click_and_filter_paste_stays_in_the_filter() {
        let (mut app, _rx) = App::new_test();
        for i in 0..3 {
            app.history.push(store::HistRow {
                id: i + 1,
                ts_ms: store::now_ms(),
                lang: "ja".into(),
                speaker: 1,
                src: format!("line {i}"),
                en: String::new(),
            });
        }
        app.tab = Tab::History;
        app.hist_sel = 0;
        let _ = snap(&app, 112, 28);
        let hit = app
            .hit_regions
            .borrow()
            .iter()
            .find(|r| matches!(r.target, HitTarget::HistRow(1)))
            .copied()
            .expect("visible history row is clickable");
        handle_mouse(&mut app, MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hit.x + 1,
            row: hit.y,
            modifiers: KeyModifiers::empty(),
        });
        assert_eq!(app.hist_sel, 1);

        app.filter_typing = true;
        app.hist_filter = Some(String::new());
        let _ = snap(&app, 112, 28);
        assert!(app.hit_regions.borrow().is_empty(), "modal filter blocks hidden controls");
        handle_paste(&mut app, "coffee\n\t100%");
        assert_eq!(app.hist_filter.as_deref(), Some("coffee100%"));
    }

    #[test]
    fn every_commit_is_one_line_at_once() {
        let (mut app, mt_rx) = App::new_test();
        let w = |t: &str| WordOut { text: t.into(), join: true, start: 1.5, end: 2.0 };
        app.on_asr(AsrUi::Commit {
            words: vec![w("今日は"), w("いい天気です。")],
            speaker: 2,
            lang: "ja".into(),
        });
        assert_eq!(app.lines.len(), 1);
        assert_eq!(app.lines[0].src, "今日はいい天気です。");
        assert_eq!(app.lines[0].speaker, 2);
        assert_eq!(app.lines[0].t0, 1.5, "line keeps the commit's own start time");
        // a short unpunctuated commit is a line at once: no pause, no quiet accumulator
        app.on_asr(AsrUi::Commit { words: vec![w("明日は")], speaker: 2, lang: "ja".into() });
        assert_eq!(app.lines.len(), 2);
        assert_eq!(app.lines[1].src, "明日は");
        let mut beams = Vec::new();
        while let Ok(mt::MtReq::Translate { id, beam, .. }) = mt_rx.try_recv() {
            assert_ne!(id, 0);
            beams.push(beam);
        }
        assert_eq!(beams, vec![4, 4], "one final beam-4 translation per commit");
    }

    #[test]
    fn multi_sentence_commit_stays_one_line_one_translation() {
        let (mut app, mt_rx) = App::new_test();
        let w = |t: &str| WordOut { text: t.into(), join: true, start: 0.0, end: 0.1 };
        app.on_asr(AsrUi::Commit {
            words: vec![w("今日は。"), w("明日は")],
            speaker: 1,
            lang: "ja".into(),
        });
        assert_eq!(app.lines.len(), 1);
        assert_eq!(app.lines[0].src, "今日は。明日は");
        // the whole commit goes to the translator: no hard cut of the translation input
        match mt_rx.try_recv() {
            Ok(mt::MtReq::Translate { text, beam, .. }) => {
                assert_eq!(text, "今日は。明日は");
                assert_eq!(beam, 4);
            }
            _ => panic!("no translation queued for the commit"),
        }
    }

    #[test]
    fn live_draft_is_retired_by_its_commit() {
        let (mut app, _mt_rx) = App::new_test();
        let w = |t: &str| WordOut { text: t.into(), join: true, start: 0.0, end: 0.1 };
        app.on_asr(AsrUi::Partial {
            open: vec![w("会議は")],
            tail: vec![w("三時からです。")],
            live: "会議は三時からです。".into(),
            lang: "ja".into(),
        });
        assert_eq!(app.partial, "会議は三時からです。");
        assert_eq!(app.live_src, "会議は三時からです。");
        assert!(app.lines.is_empty(), "a draft is not a transcript line");
        app.on_asr(AsrUi::Commit {
            words: vec![w("会議は"), w("四時からです。")],
            speaker: 1,
            lang: "ja".into(),
        });
        assert_eq!(app.lines.len(), 1);
        assert_eq!(app.lines[0].src, "会議は四時からです。");
        assert!(app.live_src.is_empty(), "the draft must not linger beside its commit");
    }

    #[test]
    fn live_translation_of_open_sentence() {
        let (mut app, mt_rx) = App::new_test();
        app.trans_on = true;
        app.live_at = Instant::now() - Duration::from_secs(1);
        let w = |t: &str| WordOut { text: t.into(), join: true, start: 0.0, end: 0.1 };
        app.on_asr(AsrUi::Partial {
            open: vec![w("今日は")],
            tail: vec![],
            live: "今日は".into(),
            lang: "ja".into(),
        });
        let (rev, epoch) = match mt_rx.try_recv() {
            Ok(mt::MtReq::Translate { id, rev, epoch, text, beam, .. }) => {
                assert_eq!(id, 0);
                assert_eq!(text, "今日は");
                assert_eq!(beam, 1);
                (rev, epoch)
            }
            _ => panic!("no live translation request"),
        };
        // a result with id 0 of this draft's revision fills live_en, not a committed line
        app.bg_rx = {
            let (tx, rx) = channel::<BgMsg>();
            tx.send(BgMsg::Translation {
                id: 0,
                rev,
                epoch,
                result: Ok("As for today".into()),
                ms: 5,
            })
            .unwrap();
            rx
        };
        app.drain_msgs();
        assert_eq!(app.live_en, "As for today");
        assert!(app.lines.is_empty());
    }

    /// Text A's preview must never be drawn under a draft that already reads B — even when the
    /// throttle suppressed the request for B (no new request was made at all).
    #[test]
    fn draft_change_retires_the_old_preview_without_a_new_request() {
        let (mut app, mt_rx) = App::new_test();
        app.live_at = Instant::now() - Duration::from_secs(1);
        let w = |t: &str| WordOut { text: t.into(), join: true, start: 0.0, end: 0.1 };
        app.on_asr(AsrUi::Partial {
            open: vec![w("今日は")],
            tail: vec![],
            live: "今日は".into(),
            lang: "ja".into(),
        });
        let (rev_a, epoch) = match mt_rx.try_recv() {
            Ok(mt::MtReq::Translate { id, rev, epoch, .. }) => {
                assert_eq!(id, 0);
                (rev, epoch)
            }
            _ => panic!("no preview requested for A"),
        };
        // A's reply lands while A is still the draft
        app.bg_rx = {
            let (tx, rx) = channel::<BgMsg>();
            tx.send(BgMsg::Translation {
                id: 0,
                rev: rev_a,
                epoch,
                result: Ok("As for today".into()),
                ms: 5,
            })
            .unwrap();
            rx
        };
        app.drain_msgs();
        assert_eq!(app.live_en, "As for today");
        // the draft moves on to B inside the throttle window: no request goes out…
        app.on_asr(AsrUi::Partial {
            open: vec![w("明日は")],
            tail: vec![],
            live: "明日は".into(),
            lang: "ja".into(),
        });
        assert!(mt_rx.try_recv().is_err(), "throttled: no request for B yet");
        // …but A's English is gone, and a late reply for A is refused
        assert!(app.live_en.is_empty(), "B must not display A's translation");
        app.bg_rx = {
            let (tx, rx) = channel::<BgMsg>();
            tx.send(BgMsg::Translation {
                id: 0,
                rev: rev_a,
                epoch,
                result: Ok("As for today".into()),
                ms: 5,
            })
            .unwrap();
            rx
        };
        app.drain_msgs();
        assert!(app.live_en.is_empty(), "a reply for retired revision A is ignored");
        // the ticker also shows nothing from A while B waits for its own preview
        let out = snap(&app, 104, 28);
        assert!(!out.contains("As for today"), "A's English leaked into B's ticker");
        // once the window has passed, B gets its preview with no further ASR update at all
        app.live_at = Instant::now() - Duration::from_secs(1);
        tick(&mut app);
        match mt_rx.try_recv() {
            Ok(mt::MtReq::Translate { id, rev, epoch: e, text, beam, .. }) => {
                assert_eq!(id, 0);
                assert_eq!(text, "明日は", "the stale throttle did not block B");
                assert_eq!(beam, 1, "previews stay greedy");
                assert!(rev > rev_a, "B is a newer revision than A");
                assert_eq!(e, epoch, "same listening session");
            }
            _ => panic!("a stable draft must get its preview after the throttle window"),
        }
    }

    /// A preview from another session, from before Stop, or after the draft was cleared can never
    /// fill the ticker.
    #[test]
    fn preview_replies_from_other_epochs_and_cleared_drafts_are_ignored() {
        let (mut app, mt_rx) = App::new_test();
        app.live_at = Instant::now() - Duration::from_secs(1);
        let w = |t: &str| WordOut { text: t.into(), join: true, start: 0.0, end: 0.1 };
        app.epoch = 3;
        app.on_asr(AsrUi::Partial {
            open: vec![w("会議は")],
            tail: vec![],
            live: "会議は".into(),
            lang: "ja".into(),
        });
        let (rev, epoch) = match mt_rx.try_recv() {
            Ok(mt::MtReq::Translate { id, rev, epoch, .. }) => {
                assert_eq!(id, 0);
                (rev, epoch)
            }
            _ => panic!("no preview requested"),
        };
        assert_eq!(epoch, 3);
        let reply = |rv: u64, ep: u64| {
            let (tx, rx) = channel::<BgMsg>();
            tx.send(BgMsg::Translation {
                id: 0,
                rev: rv,
                epoch: ep,
                result: Ok("stale English".into()),
                ms: 5,
            })
            .unwrap();
            rx
        };
        // wrong epoch (an earlier listening session)
        app.bg_rx = reply(rev, 2);
        app.drain_msgs();
        assert!(app.live_en.is_empty(), "a reply from an older session is dropped");
        // right epoch, wrong revision
        app.bg_rx = reply(rev.wrapping_sub(1), epoch);
        app.drain_msgs();
        assert!(app.live_en.is_empty(), "a reply for an older revision is dropped");
        // after Stop: the draft is gone, so even the matching reply must not resurrect it
        app.listening = true;
        app.bg_rx = {
            let (tx, rx) = channel::<BgMsg>();
            tx.send(BgMsg::Asr(AsrUi::Stopped { epoch: 3 })).unwrap();
            rx
        };
        app.drain_msgs();
        assert!(!app.listening);
        assert!(app.live_src.is_empty(), "Stop retires the draft");
        app.bg_rx = reply(rev, epoch);
        app.drain_msgs();
        assert!(app.live_en.is_empty(), "no ticker text after Stop");
        // and a reply arriving after 'c' cleared the screen is equally ignored
        app.on_asr(AsrUi::Partial {
            open: vec![w("会議は")],
            tail: vec![],
            live: "会議は".into(),
            lang: "ja".into(),
        });
        let (rev2, epoch2) = match mt_rx.try_recv() {
            Ok(mt::MtReq::Translate { id, rev, epoch, .. }) => {
                assert_eq!(id, 0);
                (rev, epoch)
            }
            _ => panic!("no preview requested"),
        };
        app.request_clear();
        app.bg_rx = reply(rev2, epoch2);
        app.drain_msgs();
        assert!(app.live_en.is_empty(), "no ticker text after the screen was cleared");
    }

    /// The ticker tells the truth in every state: off, unavailable (dead worker), a failed preview
    /// (never shown as English), and pending.
    #[test]
    fn ticker_separates_unavailable_and_error_from_translation_off() {
        let (mut app, _mt_rx) = App::new_test();
        app.listening = true;
        app.live_src = "会議は".into();
        app.live_lang = "ja".into();
        app.trans_on = false;
        let off = snap(&app, 104, 28);
        assert!(off.contains("(translation off)"), "off is labelled as off");
        assert!(!off.contains("unavailable"));

        app.trans_on = true;
        app.mt_down = true;
        let down = snap(&app, 104, 28);
        assert!(down.contains("(translation unavailable)"), "a dead MT worker is not 'off'");
        assert!(!down.contains("(translation off)"));

        // a preview that failed: flagged, with no reason string passed off as English text
        app.mt_down = false;
        app.live_rev = 5;
        app.bg_rx = {
            let (tx, rx) = channel::<BgMsg>();
            tx.send(BgMsg::Translation {
                id: 0,
                rev: 5,
                epoch: app.epoch,
                result: Err("ort session died".into()),
                ms: 5,
            })
            .unwrap();
            rx
        };
        app.drain_msgs();
        assert!(app.live_err, "the failed preview is flagged, not stored as text");
        assert!(app.live_en.is_empty(), "no error string in live_en");
        let err = snap(&app, 104, 28);
        assert!(err.contains("(translation unavailable)"));
        assert!(!err.contains("ort session died"), "the reason is not shown as English");
        assert!(!err.contains("(translation off)"));

        // a good reply clears the flag and shows the English
        app.live_rev = 6;
        app.bg_rx = {
            let (tx, rx) = channel::<BgMsg>();
            tx.send(BgMsg::Translation {
                id: 0,
                rev: 6,
                epoch: app.epoch,
                result: Ok("The meeting".into()),
                ms: 5,
            })
            .unwrap();
            rx
        };
        app.drain_msgs();
        assert!(!app.live_err);
        assert!(snap(&app, 104, 28).contains("The meeting"));
    }

    /// MT overload is bounded at the real hand-off: with a stalled consumer (no worker popping a
    /// single request) the queue holds exactly MAX_PENDING_FINALS lines and the evicted committed
    /// line gets an explicit unavailable result — on screen and in state.db — never silent loss.
    #[test]
    fn mt_overload_reports_the_dropped_line_as_unavailable() {
        let (mut app, mt_rx) = App::new_test();
        app.store = Some(store::Store::open(std::path::Path::new(":memory:")).unwrap());
        app.session_id = app.store.as_ref().map(|s| s.new_session("ja").unwrap());
        let w = |t: &str| WordOut { text: t.into(), join: true, start: 0.0, end: 0.1 };
        for i in 0..=mt::MAX_PENDING_FINALS {
            app.on_asr(AsrUi::Commit {
                words: vec![w(&format!("行{i}"))],
                speaker: 1,
                lang: "ja".into(),
            });
        }
        // the consumer never popped: only the bound is still waiting, the oldest line was evicted
        let mut pending = 0;
        while mt_rx.try_recv().is_ok() {
            pending += 1;
        }
        assert_eq!(pending, mt::MAX_PENDING_FINALS, "pending stays bounded at the hand-off");
        // the evicted line says why, and is not left on `translating…`
        assert_eq!(app.lines[0].state, LineState::Unavailable);
        assert!(app.lines[0].en.contains("backlog"), "reason: {}", app.lines[0].en);
        assert!(app.lines[1..].iter().all(|l| l.state == LineState::Translating));
        assert!(app.status.contains("backlog"), "overload is announced: {}", app.status);
        let h = app.store.as_ref().unwrap().history(None);
        assert!(
            h.iter().any(|r| r.en.contains("backlog")),
            "the unavailable result is stored on that line's row"
        );
    }

    /// Worker loss retires every waiting line at once: nothing stays on `translating…` and the
    /// pending preview dies with the worker (sources untouched).
    #[test]
    fn mt_worker_loss_retires_waiting_lines() {
        let (mut app, _mt) = App::new_test();
        let w = |t: &str| WordOut { text: t.into(), join: true, start: 0.0, end: 0.1 };
        app.on_asr(AsrUi::Commit {
            words: vec![w("会議は"), w("三時からです。")],
            speaker: 1,
            lang: "ja".into(),
        });
        assert_eq!(app.lines[0].state, LineState::Translating);
        app.live_pending = true;
        app.bg_tx.send(BgMsg::MtDown("MT worker stopped".into())).unwrap();
        app.drain_msgs();
        assert!(app.mt_down);
        assert_eq!(app.lines[0].state, LineState::Unavailable, "no line waits on a dead worker");
        assert!(app.lines[0].en.contains("translation unavailable"));
        assert_eq!(app.lines[0].src, "会議は三時からです。", "the source is untouched");
        assert!(!app.live_pending, "the in-flight preview died with the worker");
    }

    #[test]
    fn english_spacing_and_passthrough() {
        let (mut app, _mt_rx) = App::new_test();
        let w = |t: &str, j: bool| WordOut { text: t.into(), join: j, start: 0.0, end: 0.1 };
        app.on_asr(AsrUi::Commit {
            words: vec![w("Hello", false), w("world", false), w(".", true)],
            speaker: 0,
            lang: "en".into(),
        });
        assert_eq!(app.lines.len(), 1);
        assert_eq!(app.lines[0].src, "Hello world.");
        assert_eq!(app.lines[0].en, "Hello world.");
    }

    /// A hedged tinylid verdict (EN at 42% while the recognizer is in ja) is a hint only: the
    /// running ja session keeps its language, and its lines keep being translated ja→en.
    #[test]
    fn hedged_en_verdict_does_not_stop_ja_translation() {
        let (mut app, mt_rx) = App::new_test();
        app.cur_lang = "ja".into();
        app.trans_on = true;
        app.live_at = Instant::now() - Duration::from_secs(1);
        app.on_asr(AsrUi::Lang {
            lang: "ja".into(),
            guess: "en".into(),
            p: 0.42,
            speech_s: 1.0,
            sure: false,
            reset: false,
        });
        assert_eq!(app.cur_lang, "ja", "a hedged verdict never becomes the active language");
        assert_eq!(app.lang_guess, "en", "the hedge is kept as a display hint");
        assert!(!app.lang_sure);
        // the draft still gets its greedy ja→en preview and the commit its beam-4 translation
        let w = |t: &str| WordOut { text: t.into(), join: true, start: 0.0, end: 0.5 };
        app.on_asr(AsrUi::Partial {
            open: vec![w("会議は")],
            tail: vec![],
            live: "会議は".into(),
            lang: "ja".into(),
        });
        app.on_asr(AsrUi::Commit {
            words: vec![w("会議は"), w("三時からです。")],
            speaker: 1,
            lang: "ja".into(),
        });
        assert_eq!(app.lines.len(), 1);
        assert_eq!(app.lines[0].lang, "ja");
        assert_eq!(app.lines[0].state, LineState::Translating, "ja lines are still translated");
        let mut ids = Vec::new();
        while let Ok(mt::MtReq::Translate { id, beam, .. }) = mt_rx.try_recv() {
            ids.push((id, beam));
        }
        assert_eq!(ids, vec![(1, 4), (0, 1)], "beam-4 line first, then the greedy preview");
        // the footer hint carries the hedge beside the active language
        let out = snap(&app, 104, 28);
        assert!(out.contains("src JA"), "the badge stays the running language");
        assert!(out.contains("mode JA→EN"), "the active mode stays visible beside the source");
        assert!(out.contains("lid? EN"), "the hedge is shown as an unconfirmed hint");
    }

    /// A line's language is the recognizer's, never the UI's belief: a stale EN badge must not turn a
    /// ja commit into an untranslated English source line.
    #[test]
    fn caption_language_comes_from_the_recognizer_not_the_probe() {
        let (mut app, mt_rx) = App::new_test();
        app.cur_lang = "en".into(); // stale badge from an earlier probe
        app.trans_on = true;
        let w = |t: &str| WordOut { text: t.into(), join: true, start: 0.0, end: 0.5 };
        app.on_asr(AsrUi::Commit {
            words: vec![w("会議は"), w("三時からです。")],
            speaker: 1,
            lang: "ja".into(),
        });
        assert_eq!(app.lines.len(), 1);
        assert_eq!(app.lines[0].lang, "ja", "the commit's own language wins");
        assert_eq!(app.lines[0].state, LineState::Translating);
        match mt_rx.try_recv() {
            Ok(mt::MtReq::Translate { id, beam, .. }) => {
                assert_ne!(id, 0);
                assert_eq!(beam, 4);
            }
            _ => panic!("a ja commit must be translated whatever the badge says"),
        }
    }

    /// A confirmed switch replays only unfrozen audio: nothing already finalized is cleared from the
    /// screen or deleted from the saved session, and the new language's lines are pass-through.
    #[test]
    fn confirmed_switch_keeps_finalized_lines_and_saved_history() {
        let (mut app, mt_rx) = App::new_test();
        app.cur_lang = "ja".into();
        app.trans_on = true;
        let st = store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let sid = st.new_session("ja").unwrap();
        app.store = Some(st);
        app.session_id = Some(sid);
        let w = |t: &str| WordOut { text: t.into(), join: true, start: 0.0, end: 0.5 };
        app.on_asr(AsrUi::Commit {
            words: vec![w("会議は"), w("三時からです。")],
            speaker: 1,
            lang: "ja".into(),
        });
        // its translation lands, so the line is finalized on screen and in the DB
        app.bg_rx = {
            let (tx, rx) = channel::<BgMsg>();
            tx.send(BgMsg::Translation {
                id: 1,
                rev: 0,
                epoch: app.epoch,
                result: Ok("The meeting is at three.".into()),
                ms: 5,
            })
            .unwrap();
            rx
        };
        app.drain_msgs();
        assert_eq!(app.lines[0].state, LineState::Done);
        while mt_rx.try_recv().is_ok() {}

        // tinylid confirms English at 20 s of speech: the session switches and replays
        app.on_asr(AsrUi::Lang {
            lang: "en".into(),
            guess: "en".into(),
            p: 0.92,
            speech_s: 20.0,
            sure: true,
            reset: true,
        });
        assert_eq!(app.cur_lang, "en");
        assert_eq!(app.lines.len(), 1, "a confirmed switch never clears finalized lines");
        assert_eq!(app.lines[0].src, "会議は三時からです。");
        assert_eq!(app.lines[0].lang, "ja");
        assert_eq!(
            app.store.as_ref().unwrap().history(None).len(),
            1,
            "saved rows of the session must survive the switch"
        );

        // the replayed unfrozen audio only produces new words: no re-decode of the finalized prefix
        let we = |t: &str| WordOut { text: t.into(), join: false, start: 0.0, end: 0.5 };
        app.on_asr(AsrUi::Commit {
            words: vec![we("Good"), we("morning")],
            speaker: 1,
            lang: "en".into(),
        });
        assert_eq!(app.lines.len(), 2);
        assert_eq!(app.lines[1].lang, "en");
        assert_eq!(app.lines[1].src, "Good morning");
        assert_eq!(app.lines[1].state, LineState::Source, "English is pass-through");
        assert!(mt_rx.try_recv().is_err(), "no translation queued for the English line");
    }

    /// 'c' clears the screen only: saved rows survive in state.db and a translation still in
    /// flight still lands (its hidden line is updated and written back to SQLite).
    #[test]
    fn clear_clears_the_screen_not_the_saved_lines() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target-test-scratch");
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join(format!("j2e-clear-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let (mut app, _mt_rx) = App::new_test();
        app.store = Some(store::Store::open(&db).unwrap());
        app.session_id = app.store.as_ref().map(|s| s.new_session("ja").unwrap());
        let w = |t: &str| WordOut { text: t.into(), join: true, start: 1.0, end: 2.0 };
        app.on_asr(AsrUi::Commit { words: vec![w("今日はいい天気です。")], speaker: 2, lang: "ja".into() });
        app.on_asr(AsrUi::Commit { words: vec![w("明日は")], speaker: 2, lang: "ja".into() });
        let (done_id, pending_id) = (app.lines[0].id, app.lines[1].id);
        app.on_translation(done_id, 0, app.epoch, Ok("It's nice today.".into()), 5);
        app.partial = "明日は".into();
        app.request_clear();
        assert!(app.vis_lines().is_empty(), "screen is empty after c");
        assert!(app.partial.is_empty(), "draft retired");
        assert_eq!(app.lines.len(), 1, "only the in-flight line stays in memory");
        assert_eq!(app.lines[0].id, pending_id);
        // the pending translation finishes after the clear
        app.on_translation(pending_id, 0, app.epoch, Ok("Tomorrow".into()), 5);
        assert_eq!(app.lines[0].en, "Tomorrow");
        let h = app.store.as_ref().unwrap().history(None);
        assert_eq!(h.len(), 2, "no saved row was deleted by the clear");
        assert!(h.iter().any(|r| r.src == "今日はいい天気です。" && r.en == "It's nice today."));
        assert!(h.iter().any(|r| r.src == "明日は" && r.en == "Tomorrow" && r.speaker == 2));
        assert!(app.transcript_text().is_empty(), "only on-screen lines are copied/exported");
        // a new commit after the clear shows up again (the cutoff sits before it)
        app.on_asr(AsrUi::Commit { words: vec![w("了解です。")], speaker: 2, lang: "ja".into() });
        assert_eq!(app.vis_lines().len(), 1, "new lines are visible again");
        assert_eq!(app.vis_lines()[0].src, "了解です。");
        assert_eq!(app.store.as_ref().unwrap().history(None).len(), 3, "row added, none deleted");
        drop(app);
        for f in [format!("j2e-clear-{}.db", std::process::id()), format!("j2e-clear-{}.db-wal", std::process::id()), format!("j2e-clear-{}.db-shm", std::process::id())] {
            let _ = std::fs::remove_file(dir.join(f));
        }
    }

    /// A capture failure must be visible and must end listening — never look like silence.
    #[test]
    fn capture_failure_is_visible_and_exits_listening() {
        let (mut app, _mt) = App::new_test();
        app.store = Some(store::Store::open(std::path::Path::new(":memory:")).unwrap());
        app.session_id = app.store.as_ref().map(|s| s.new_session("ja").unwrap());
        app.listening = true;
        app.epoch = 9;
        app.bg_tx
            .send(BgMsg::Fatal("Audio capture: GetNextPacketSize: device removed".into()))
            .unwrap();
        app.bg_tx.send(BgMsg::Asr(AsrUi::Stopped { epoch: 9 })).unwrap();
        app.drain_msgs();
        assert!(!app.listening, "a failed device ends listening");
        assert_eq!(app.status_kind, StatusKind::Err, "the failure stays visible as an error");
        assert!(app.status.contains("device removed"), "status: {}", app.status);
        assert!(app.session_id.is_none(), "the history session is closed");
    }

    /// Quit: the flushed tail `Commit` is drained and saved once before the history session closes;
    /// repeating Quit/Stop afterwards is a safe no-op.
    #[test]
    fn quit_drains_tail_commit_before_closing_and_repeat_quit_is_safe() {
        let (mut app, _mt) = App::new_test();
        app.store = Some(store::Store::open(std::path::Path::new(":memory:")).unwrap());
        app.session_id = app.store.as_ref().map(|s| s.new_session("ja").unwrap());
        app.listening = true;
        app.epoch = 4;
        let w = |t: &str| WordOut { text: t.into(), join: true, start: 0.0, end: 0.5 };
        // the capture thread's flush + the ASR worker's final events, queued behind the quit
        app.bg_tx
            .send(BgMsg::Asr(AsrUi::Commit { words: vec![w("最後の文です。")], speaker: 1, lang: "ja".into() }))
            .unwrap();
        app.bg_tx.send(BgMsg::Asr(AsrUi::Stopped { epoch: 4 })).unwrap();
        let t0 = Instant::now();
        app.shutdown();
        assert!(t0.elapsed() < Duration::from_secs(1), "shutdown drained what was queued");
        assert!(!app.listening);
        assert_eq!(app.session_id, None, "history session closed once");
        let h = app.store.as_ref().unwrap().history(None);
        assert_eq!(h.len(), 1, "the tail was saved exactly once");
        assert_eq!(h[0].src, "最後の文です。");
        // repeated Quit/Stop after the session ended: no panic, no duplicate row, no reopen
        app.shutdown();
        app.request_stop();
        assert_eq!(app.store.as_ref().unwrap().history(None).len(), 1);
        assert_eq!(app.session_id, None);
    }

    /// Repeated Stop is cheap and never changes the session identity; a stale `Stopped` from the
    /// previous session cannot end the session that replaced it.
    #[test]
    fn repeated_stop_is_safe_and_stale_stopped_cannot_stomp_a_new_session() {
        let (mut app, _mt) = App::new_test();
        app.store = Some(store::Store::open(std::path::Path::new(":memory:")).unwrap());
        app.session_id = app.store.as_ref().map(|s| s.new_session("ja").unwrap());
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        app.cap = Some(audio::Capture { stop: stop.clone(), join: None });
        app.listening = true;
        app.epoch = 7;
        app.toggle_listen();
        assert!(stop.load(std::sync::atomic::Ordering::SeqCst), "Stop signals the capture thread");
        assert_eq!(app.epoch, 7, "Stop never changes the session identity");
        let t0 = Instant::now();
        app.toggle_listen();
        app.toggle_listen();
        assert!(t0.elapsed() < Duration::from_millis(200), "Stop never waits on capture/recognition");
        assert!(app.stopping);
        // a Stopped from an older session must not touch this one
        app.bg_tx.send(BgMsg::Asr(AsrUi::Stopped { epoch: 6 })).unwrap();
        app.drain_msgs();
        assert!(app.listening, "stale Stopped ignored");
        assert!(app.session_id.is_some(), "the new session's history row is kept");
        // this session's own Stopped ends it, and a duplicate is harmless
        app.bg_tx.send(BgMsg::Asr(AsrUi::Stopped { epoch: 7 })).unwrap();
        app.drain_msgs();
        assert!(!app.listening);
        assert!(app.session_id.is_none());
        app.bg_tx.send(BgMsg::Asr(AsrUi::Stopped { epoch: 7 })).unwrap();
        app.drain_msgs();
        assert!(!app.listening, "duplicate Stopped is a safe no-op");
    }

    /// A capture that failed after its `Start` was accepted keeps its error on screen: the ended
    /// session's own "Listening" status cannot replace it.
    #[test]
    fn failed_capture_startup_keeps_its_error_after_the_session_stops() {
        let (mut app, _mt) = App::new_test();
        app.epoch = 5;
        let msg = "Audio capture error: activate audio client: no device";
        app.startup_err = Some((5, msg.into()));
        app.flash(msg, StatusKind::Err);
        // the worker had already processed the accepted Start and reported Listening
        app.bg_tx.send(BgMsg::Status("Listening · ja · beam 4".into())).unwrap();
        app.bg_tx.send(BgMsg::Asr(AsrUi::Stopped { epoch: 5 })).unwrap();
        app.drain_msgs();
        assert!(!app.listening, "nothing is left listening");
        assert_eq!(app.status_kind, StatusKind::Err);
        assert!(app.status.contains("Audio capture error"), "status: {}", app.status);
    }

    /// Quit must never hang on a wedged capture device: once the drain deadline has passed the join
    /// is bounded, and a thread that has not returned is detached instead of joined.
    #[test]
    fn quit_join_is_bounded_when_the_capture_thread_never_returns() {
        let (mut app, _mt) = App::new_test();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (hold_tx, hold_rx) = channel::<()>();
        let j = std::thread::spawn(move || {
            // a device that never returns: the thread ends only when the test releases it
            let _ = hold_rx.recv();
        });
        app.cap = Some(audio::Capture { stop: stop.clone(), join: Some(j) });
        app.listening = true;
        app.epoch = 2;
        let t0 = Instant::now();
        app.shutdown();
        assert!(t0.elapsed() < Duration::from_secs(8), "quit stayed inside its deadline");
        assert!(stop.load(std::sync::atomic::Ordering::SeqCst), "stop was signalled before waiting");
        assert!(app.cap.is_none(), "the capture handle is released, not joined forever");
        drop(hold_tx); // let the detached fake thread end
    }

    /// Wrapped screen rows are the scroll unit: Up/mouse from follow move exactly one visual row,
    /// an append while paused keeps the reading position and is counted, End resumes the bottom,
    /// and an unchanged redraw never rewraps the history.
    #[test]
    fn wrapped_rows_are_the_live_scroll_unit() {
        let (mut app, _mt) = App::new_test();
        app.listening = true;
        let ja = "今日はいい天気なので、公園を散歩しましょう。それから駅前でコーヒーを買って、友達と待ち合わせる予定です。";
        let en = "It is a fine day, so let us walk in the park, then buy coffee by the station and wait for a friend.";
        let push = |app: &mut App, i: u64| {
            app.lines.push(Line {
                id: i,
                db_id: None,
                lang: "ja".into(),
                p: 0.95,
                speaker: 1,
                src: format!("{ja}{i}"),
                en: format!("{en} {i}"),
                t0: i as f32,
                state: LineState::Done,
            });
        };
        for i in 1..=6 {
            push(&mut app, i);
        }

        let mut term = Terminal::new(TestBackend::new(72, 16)).unwrap();
        term.draw(|f| ui::draw(f, &app)).unwrap();
        let max0 = app.max_scroll.get();
        assert!(max0 > 0, "six wrapped captions are taller than the 16-row screen");
        assert!(app.follow, "a fresh view follows the bottom");
        assert_eq!(app.wrap_passes.get(), 1, "the first draw wraps once");

        // an unchanged frame rewraps nothing
        term.draw(|f| ui::draw(f, &app)).unwrap();
        assert_eq!(app.wrap_passes.get(), 1, "an unchanged redraw must not rewrap history");

        // Up from follow = exactly one wrapped row, and the view pauses
        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert!(!app.follow, "Up leaves follow");
        assert_eq!(app.scroll, max0 - 1, "Up from follow is one visual row, not one caption");

        // a caption landing while paused keeps the reading position and is counted
        app.push_line(format!("{ja}7"), 1, 7.0, "ja".into());
        assert_eq!(app.scroll, max0 - 1, "the paused top row does not move on append");
        assert_eq!(app.new_since_pause, 1, "the new caption is counted");
        term.draw(|f| ui::draw(f, &app)).unwrap();
        assert!(app.max_scroll.get() > max0, "the appended caption wrapped below the view");
        let paused = snap(&app, 72, 16);
        assert!(paused.contains("paused"), "the header says the view is paused");
        assert!(paused.contains("1 new"), "the header counts the new captions");

        // the wheel steps one visual row too and never jumps to the bottom
        handle_mouse(
            &mut app,
            MouseEvent { kind: MouseEventKind::ScrollUp, column: 0, row: 0, modifiers: KeyModifiers::NONE },
        );
        assert_eq!(app.scroll, max0 - 2, "wheel up is one wrapped row");
        handle_mouse(
            &mut app,
            MouseEvent { kind: MouseEventKind::ScrollDown, column: 0, row: 0, modifiers: KeyModifiers::NONE },
        );
        assert_eq!(app.scroll, max0 - 1, "wheel down is one wrapped row");

        // End resumes the bottom and clears the counter
        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        assert!(app.follow, "End resumes the bottom");
        assert_eq!(app.scroll, app.max_scroll.get());
        assert_eq!(app.new_since_pause, 0, "following again clears the new-caption count");

        // a translation landing and a 'c' cutoff both invalidate the cached rows
        let before = app.wrap_passes.get();
        app.lines[0].en = "late translation".into();
        term.draw(|f| ui::draw(f, &app)).unwrap();
        assert_eq!(app.wrap_passes.get(), before + 1, "a translation update rewraps once");
        term.draw(|f| ui::draw(f, &app)).unwrap();
        assert_eq!(app.wrap_passes.get(), before + 1, "and then stays cached");
        app.view_cut = 3;
        app.set_follow(true);
        term.draw(|f| ui::draw(f, &app)).unwrap();
        assert_eq!(app.wrap_passes.get(), before + 2, "the 'c' cutoff invalidates the cache");
        assert!(app.max_scroll.get() > 0, "the captions after the cutoff still wrap and scroll");
        app.view_cut = app.lines.len();
        term.draw(|f| ui::draw(f, &app)).unwrap();
        assert_eq!(app.max_scroll.get(), 0, "nothing is left above the cutoff");
    }

    /// 80x24 reads English at full width with a visible `s` source shortcut, falls back to the
    /// spoken source where no translation exists, and `s` swaps to the source; 120x32 keeps the
    /// aligned source │ english columns. Four tabs and the footer stay put in both sizes.
    #[test]
    fn narrow_layout_reads_english_full_width_wide_keeps_the_columns() {
        let (mut app, _mt) = App::new_test();
        app.listening = true;
        app.lines.push(Line {
            id: 1,
            db_id: None,
            lang: "ja".into(),
            p: 0.95,
            speaker: 1,
            src: "今日はいい天気なので、公園を散歩しましょう。".into(),
            en: "It is a fine day, so let us walk in the park.".into(),
            t0: 1.0,
            state: LineState::Done,
        });
        // no translation ever arrived: the narrow view must show the source, not a blank half
        app.lines.push(Line {
            id: 2,
            db_id: None,
            lang: "ja".into(),
            p: 0.90,
            speaker: 2,
            src: "明日の会議は三時からです。".into(),
            en: "translation unavailable: MT worker stopped".into(),
            t0: 2.0,
            state: LineState::Unavailable,
        });

        // English pass-through: nothing to pair it with, so it owns the whole row when wide
        app.lines.push(Line {
            id: 3,
            db_id: None,
            lang: "en".into(),
            p: 0.95,
            speaker: 3,
            src: "This English sentence is long enough that it only fits when it owns the row.".into(),
            en: "This English sentence is long enough that it only fits when it owns the row.".into(),
            t0: 3.0,
            state: LineState::Source,
        });

        let narrow = snap(&app, 80, 24);
        assert!(narrow.contains("Pikachu"), "the speaker name is a clear header");
        assert!(
            narrow.lines().any(|r| r.contains("JA") && r.contains("It is a fine day, so let us walk in the park.")),
            "80x24 spends the whole width on the English and keeps the language tag"
        );
        // wide CJK glyphs occupy two buffer cells, so compare with the padding stripped
        let flush = |t: &str| t.replace(' ', "");
        assert!(
            flush(&narrow).contains("明日の会議は三時からです。"),
            "a line without a translation falls back to the spoken source"
        );
        assert!(narrow.contains("s: source"), "the source shortcut is visible at 80x24");
        for tab in ["1 Live", "2 Hist", "3 Set"] {
            assert!(narrow.contains(tab), "four tabs stay visible: {tab}");
        }
        assert!(narrow.contains("? keys"), "the footer stays");

        // `s` swaps the narrow column to the spoken source, and says so on the heading
        handle_key(&mut app, KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        assert!(app.src_view);
        let source = snap(&app, 80, 24);
        assert!(flush(&source).contains("今日はいい天気なので、公園を散歩しましょう。"));
        assert!(!source.contains("It is a fine day"), "the English gives way to the source");
        assert!(source.contains("s: output"), "the heading offers the way back");

        // back to English; the wide terminal keeps both texts on one aligned row
        handle_key(&mut app, KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        assert!(!app.src_view);
        let wide = snap(&app, 120, 32);
        assert!(wide.contains("source") && wide.contains("output · EN"), "wide keeps both headings");
        assert!(
            wide.lines()
                .any(|r| r.contains('│') && flush(r).contains("散歩") && r.contains("fine day")),
            "wide pairs the source and its English on one row"
        );
        assert!(!wide.contains("s: source"), "the narrow shortcut stays in the narrow layout");
        assert!(
            wide.lines().any(|r| r.contains("This English sentence") && r.contains("owns the row.")),
            "an English pass-through line takes the full width instead of half the window"
        );
    }

    /// Speaker names are separate colour badges; source and output columns keep one divider
    /// position on every paired row regardless of speaker name length.
    #[test]
    fn speaker_headers_are_colored_and_columns_stay_aligned() {
        let (mut app, _mt) = App::new_test();
        app.listening = true;
        app.lines.push(Line {
            id: 1, db_id: None, lang: "ja".into(), p: 0.9, speaker: 1,
            src: "短い文。".into(), en: "A short sentence.".into(), t0: 0.0, state: LineState::Done,
        });
        app.lines.push(Line {
            id: 2, db_id: None, lang: "ja".into(), p: 0.9, speaker: 2,
            src: "別の話者が話しています。".into(), en: "Another speaker is talking.".into(),
            t0: 1.0, state: LineState::Done,
        });
        let mut term = Terminal::new(TestBackend::new(120, 24)).unwrap();
        term.draw(|f| ui::draw(f, &app)).unwrap();
        let buf = term.backend().buffer().clone();
        let mut cols = Vec::new();
        for y in 0..24 {
            for x in 0..120 {
                let sym = buf.cell((x, y)).map(|c| c.symbol()).unwrap_or("");
                if sym == "│" {
                    cols.push(x);
                    break;
                }
            }
        }
        let wide = snap(&app, 120, 24);
        assert!(wide.contains("Pikachu") && wide.contains("Bulbasaur"), "each block names its speaker");
        assert!(wide.contains("▌"), "speaker blocks carry the coloured gutter");
        assert!(cols.len() >= 3, "headings plus paired rows carry a divider: {cols:?}");
        assert!(cols.windows(2).all(|w| w[0] == w[1]), "divider column drifted: {cols:?}");
        let colors: Vec<_> = (1..=6).map(theme::speaker_color).collect();
        for i in 0..colors.len() {
            for j in i + 1..colors.len() {
                assert_ne!(colors[i], colors[j], "speaker colours must differ");
            }
        }
    }

    /// English breaks between words; only a token longer than a whole row is hard-broken, and
    /// Japanese (no spaces) still breaks per character.
    #[test]
    fn english_wraps_at_words_and_only_long_tokens_hard_break() {
        let (mut app, _mt) = App::new_test();
        let en = "It is a fine day, so let us walk in the park, then buy coffee by the station.";
        app.lines.push(Line {
            id: 1,
            db_id: None,
            lang: "ja".into(),
            p: 0.95,
            speaker: 1,
            src: "今日はいい天気なので、公園を散歩しましょう。".into(),
            en: en.into(),
            t0: 1.0,
            state: LineState::Done,
        });
        let narrow = snap(&app, 80, 24);
        for word in en.split_whitespace().filter(|w| w.len() > 3) {
            assert!(
                narrow.contains(word),
                "word {word:?} must survive whole: English wraps at spaces, not mid-word"
            );
        }

        let as_str = |rows: &[Vec<(char, ratatui::style::Style)>]| -> Vec<String> {
            rows.iter()
                .map(|c| c.iter().map(|(ch, _)| *ch).collect::<String>())
                .collect()
        };
        // words move to the next row whole and no row carries a space at its edge
        let rows = as_str(&wrap_cells(
            vec![ratatui::text::Span::raw("The quick brown fox jumps over the lazy dog")],
            20,
        ));
        let rows: Vec<String> = rows.iter().map(|r| r.trim_end().to_string()).collect();
        assert_eq!(rows, ["The quick brown fox", "jumps over the lazy", "dog"]);

        // a single token wider than the row is the only thing that hard-breaks
        let url = "https://example.com/averylongurlthatexceedsthewidth";
        let rows = as_str(&wrap_cells(vec![ratatui::text::Span::raw(url)], 10));
        assert!(rows.len() > 1, "an oversized token still fills the row");
        assert!(rows.iter().all(|r| r.chars().map(|c| c.width().unwrap_or(1)).sum::<usize>() <= 10));
        assert_eq!(rows.concat(), url, "nothing is lost when a token is hard-broken");

        // Japanese has no spaces to break at: it keeps breaking per character
        let rows = as_str(&wrap_cells(
            vec![ratatui::text::Span::raw("今日はいい天気なので")],
            10,
        ));
        assert!(rows.iter().all(|r| r.chars().map(|c| c.width().unwrap_or(1)).sum::<usize>() <= 10));
        assert_eq!(rows.concat(), "今日はいい天気なので");
    }
}

#[cfg(test)]
impl App {
    /// App without background workers (no channels attached to files) for UI/snapshot tests.
    pub fn new_test() -> (App, mt::MtConsumer) {
        let (tx, bg_rx) = channel::<BgMsg>();
        let (asr_tx, _arx) = sync_channel::<asr::AsrMsg>(ASR_QUEUE);
        let (mt, mt_rx) = mt::mt_channel();
        let bg_tx = tx;
        let app = App {
            tab: Tab::Live,
            lines: Vec::new(),
            partial: String::new(),
            last_speaker: 0,
            live_src: String::new(),
            live_en: String::new(),
            live_sent: String::new(),
            live_pending: false,
            live_lang: String::new(),
            live_err: false,
            live_rev: 0,
            live_at: Instant::now() - Duration::from_secs(5),
            listening: false,
            started_at: None,
            cur_lang: "ja".into(),
            cur_p: 0.93,
            lang_sure: true,
            lang_guess: "ja".into(),
            level: 0.0,
            level_smooth: 0.0,
            trans_on: true,
            out_mode: OutputMode::JaEn,
            beam: 4,
            threads: 8,
            history: Vec::new(),
            hist_sel: 0,
            hist_scroll: 0,
            hist_filter: None,
            filter_typing: false,
            settings_sel: 0,
            view_cut: 0,
            src_view: false,
            scroll: 0,
            follow: true,
            new_since_pause: 0,
            show_help: false,
            status: "Ready".into(),
            status_kind: StatusKind::Ok,
            hit_regions: std::cell::RefCell::new(Vec::new()),
            hover_target: None,
            dev_info: "16 kHz mono f32 (auto-convert)".into(),
            models_ready: true,
            mt_ready: true,
            mt_down: false,
            langs_info: "ja:[ja] en:[en,es,it,pt]".into(),
            frame: 0,
            max_scroll: std::cell::Cell::new(0),
            view_rows: std::cell::Cell::new(0),
            live_rows: std::cell::RefCell::new(LiveRows {
                lw: 0,
                rw: 0,
                cut: 0,
                stamp: 0,
                src_view: false,
                rows: Vec::new(),
            }),
            wrap_passes: std::cell::Cell::new(0),
            store: None,
            session_id: None,
            next_id: 1,
            asr_tx,
            mt,
            bg_tx,
            bg_rx,
            cap: None,
            epoch: 0,
            stopping: false,
            startup_err: None,
            quit: false,
            last_lang: "ja".into(),
            last_level: Instant::now(),
            last_bg: Instant::now(),
            stall_warned: false,
            last_hb: Instant::now(),
        };
        (app, mt_rx)
    }
}
