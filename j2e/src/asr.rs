//! Speech-recognition worker: tinyasr streaming sessions (ja + en) + tinylid language ID +
//! approximate speaker-turn labels (Speaker 1..N).
//!
//! Audio path: WASAPI loopback (16 kHz mono f32) → `Session::push` → events → UI.
//! Auto mode periodically identifies the language of recent speech for the entire capture. A
//! confident change starts a recognizer in the new language and replays only unfinalized audio.
//! Forced modes skip the probe. Captions always carry their own recognizer's language.
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use tinyasr::lid;
use tinyasr::{Event, Models, Options, Session};

use crate::speaker::{SpeakerModel, Tracker};
use crate::{AsrUi, BgMsg, WordOut};

const RATE: usize = 16_000;
const KEEP_SECS: usize = 60;
// A single Japanese "word" may span a whole unpunctuated run. Don't wait for a word-boundary
// commit indefinitely. The rollover finishes the actual recognizer, not the displayed draft.
const MAX_DRAFT_SAMPLES: u64 = (6 * RATE) as u64;
// WASAPI sometimes stops delivering packets when playback pauses, so ASR never sees the silence.
const DRAFT_IDLE: Duration = Duration::from_millis(1_250);
const LID_WINDOW: u64 = (4 * RATE) as u64;
const LID_INTERVAL: u64 = RATE as u64;
const LID_MIN_SPEECH: usize = RATE;
const LID_FRESH_SPEECH: usize = RATE / 3;
const LID_CANDIDATES: [&str; 2] = ["ja", "en"];
const LID_REPEAT: f32 = 0.60;
const LID_STRONG: f32 = 0.85;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LangMode {
    Auto,
    Ja,
    En,
}

impl LangMode {
    pub fn label(self) -> &'static str {
        match self {
            LangMode::Auto => "auto",
            LangMode::Ja => "ja",
            LangMode::En => "en",
        }
    }
    pub fn next(self) -> LangMode {
        match self {
            LangMode::Auto => LangMode::Ja,
            LangMode::Ja => LangMode::En,
            LangMode::En => LangMode::Auto,
        }
    }
    fn forced(self) -> Option<&'static str> {
        match self {
            LangMode::Auto => None,
            LangMode::Ja => Some("ja"),
            LangMode::En => Some("en"),
        }
    }
}

pub enum AsrMsg {
    /// Start listening: create a session in `start_lang` (may be empty → "ja"). `epoch` identifies
    /// the capture session so a stale `End` can never stop a newer one.
    Start { beam: usize, mode: LangMode, start_lang: String, epoch: u64 },
    Audio(Vec<f32>),
    /// Apply the UI's language choice to an open capture (ignored for a stale epoch).
    SetLanguage { mode: LangMode, epoch: u64 },
    /// End of an audio stream (stop pressed or capture failed): finish the session and flush its
    /// last words. Ignored when `epoch` is not the running session's.
    End { epoch: u64 },
}

/// Language a new session opens in: a forced mode wins over the remembered language, and a forced
/// mode also skips the tinylid probe entirely (see `run`).
fn open_lang(mode: LangMode, remembered: &str) -> String {
    match mode.forced() {
        Some(l) => l.to_string(),
        None if remembered == "en" => "en".to_string(),
        None => "ja".to_string(),
    }
}

/// Where a language switch resumes feeding audio: right after the last commit, so audio that is
/// already finalized is never re-decoded (no duplicated words), clamped to the audio still kept
/// (nothing to replay anything older with) and to what has arrived (never past the newest sample).
fn replay_start(frozen_end: u64, buf_base: u64, total: u64) -> u64 {
    frozen_end.max(buf_base).min(total)
}

fn conv(w: &[tinyasr::Word], sess_base: u64) -> Vec<WordOut> {
    let base_s = sess_base as f32 / RATE as f32;
    w.iter()
        .map(|w| WordOut { text: w.text.clone(), join: w.join, start: base_s + w.start, end: base_s + w.end })
        .collect()
}

/// Speaker labeller + event router (owns the fbank embedder and the online clusters).
struct Lab {
    model: Option<SpeakerModel>,
    tr: Tracker,
    buf_base: u64,
    total: u64,
    /// Absolute sample position covered by the last commit: a language switch replays only audio
    /// after this point, so a finalized prefix is never re-decoded into a duplicate line.
    frozen_end: u64,
    /// First speech sample in the current draft, kept across revisions until it clears or commits.
    draft_from: Option<u64>,
}

/// Ticker draft: the whole open region (the re-decode's `open` plus the stream's `tail` when it has
/// one), tail-capped to its last 80 chars (leading `…` marks a cut). One replaceable draft: each
/// `Partial` replaces it whole, and a `Commit` retires it into a transcript line.
fn draft_text(open: &[tinyasr::Word], tail: &[tinyasr::Word], lang: &str) -> String {
    let mut words = conv(open, 0);
    words.extend(conv(tail, 0));
    let all = crate::join_words(&words, lang, false);
    let t = all.trim();
    if t.is_empty() {
        return String::new();
    }
    let n = t.chars().count();
    if n > 80 {
        let mut out = String::from("…");
        for c in t.chars().skip(n - 79) {
            out.push(c);
        }
        out
    } else {
        t.to_string()
    }
}

impl Lab {
    /// Speaker number (1..N, 0 = unknown) for the audio spanned by [t0, t1] (session seconds).
    fn speaker_span(&mut self, t0: f32, t1: f32, sess_base: u64, buf: &[f32]) -> usize {
        let a = sess_base + (t0.max(0.0) * RATE as f32) as u64;
        let b = sess_base + (t1.max(t0) * RATE as f32) as u64 + RATE as u64 / 50;
        let lo = a.max(self.buf_base);
        let hi = b.min(self.total);
        if hi <= lo + RATE as u64 / 5 {
            return 0;
        }
        let s = (lo - self.buf_base) as usize;
        let e = ((hi - self.buf_base) as usize).min(buf.len());
        if s >= e {
            return 0;
        }
        let Some(model) = self.model.as_ref() else { return 0 };
        match model.embed(&buf[s..e]) {
            Some(v) => self.tr.assign(&v).0,
            None => 0,
        }
    }

    /// Speaker number for a group of committed words.
    fn speaker_words(&mut self, w: &[tinyasr::Word], sess_base: u64, buf: &[f32]) -> usize {
        match (w.first(), w.last()) {
            (Some(a), Some(b)) => self.speaker_span(a.start, b.end, sess_base, buf),
            _ => 0,
        }
    }

    fn draft_is_due(&self) -> bool {
        self.draft_from.is_some_and(|start| self.total.saturating_sub(start) >= MAX_DRAFT_SAMPLES)
    }

    fn replay_unfinalized(
        &mut self,
        session: &mut Session<'_>,
        tx: &Sender<BgMsg>,
        buf: &[f32],
        lang: &str,
    ) -> u64 {
        self.draft_from = None;
        let base = replay_start(self.frozen_end, self.buf_base, self.total);
        let from = (base - self.buf_base) as usize;
        for chunk in buf[from..].chunks(RATE) {
            self.route(session.push(chunk), tx, base, buf, lang);
        }
        base
    }

    /// `lang` is the language of the session these events came out of: it travels with every
    /// caption event, so the UI never has to guess it from the language probe.
    fn route(
        &mut self,
        ev: Vec<Event>,
        tx: &Sender<BgMsg>,
        sess_base: u64,
        buf: &[f32],
        lang: &str,
    ) {
        for e in ev {
            match e {
                // tinyasr's commit is final: hand the words over whole, never trimmed against what the
                // ticker already showed (a revised draft must not leave a fragment behind).
                Event::Commit(w) => {
                    let words = conv(&w, sess_base);
                    if crate::join_words(&words, lang, false).trim().is_empty() {
                        continue;
                    }
                    self.draft_from = None;
                    // everything up to this commit's end is finalized audio
                    if let Some(last) = w.last() {
                        let end = sess_base + (last.end.max(0.0) * RATE as f32) as u64;
                        self.frozen_end = self.frozen_end.max(end);
                    }
                    let speaker = self.speaker_words(&w, sess_base, buf);
                    let _ = tx.send(BgMsg::Asr(AsrUi::Commit {
                        words,
                        speaker,
                        lang: lang.to_string(),
                    }));
                }
                // the session re-emits all committed words only when tinypar is loaded; it is not, and
                // committed lines are already final, so there is nothing to replace.
                Event::Replace(_) => {}
                Event::Partial { open, tail } => {
                    let live = draft_text(&open, &tail, lang);
                    if live.is_empty() {
                        self.draft_from = None;
                    } else if let Some(first) = open.first().or_else(|| tail.first()) {
                        let at = sess_base + (first.start.max(0.0) * RATE as f32) as u64;
                        let at = at.max(self.frozen_end).min(self.total);
                        self.draft_from = Some(self.draft_from.map_or(at, |old| old.min(at)));
                    }
                    let _ = tx.send(BgMsg::Asr(AsrUi::Partial {
                        open: conv(&open, sess_base),
                        tail: conv(&tail, sess_base),
                        live,
                        lang: lang.to_string(),
                    }));
                }
                // end-of-turn probability: the session flushes the open text as a `Commit` itself, so
                // the UI needs no separate pause signal.
                Event::Eou { .. } => {}
            }
        }
    }
}

/// Rolling language evidence, on the capture's absolute sample clock. With two languages there
/// is only one possible alternative to the active language.
struct LanguageProbe {
    since: u64,
    next_at: u64,
    heard_through: u64,
    alternate: bool,
}

impl LanguageProbe {
    fn new(since: u64) -> Self {
        Self { since, next_at: since + LID_INTERVAL, heard_through: since, alternate: false }
    }

    fn window_start(&mut self, buf_base: u64, total: u64) -> Option<u64> {
        if total < self.next_at {
            return None;
        }
        self.next_at = total + LID_INTERVAL;
        Some(total.saturating_sub(LID_WINDOW).max(buf_base).max(self.since))
    }

    /// An overlapping window must contain new speech, not just a previous turn plus silence.
    fn fresh_speech(&mut self, from: u64, ranges: &[(usize, usize)]) -> Option<usize> {
        let Some(&(_, end)) = ranges.last() else {
            self.alternate = false;
            return None;
        };
        let heard = self.heard_through.saturating_sub(from) as usize;
        let count: usize = ranges.iter().map(|&(a, b)| b - a).sum();
        let fresh: usize = ranges.iter().map(|&(a, b)| b.saturating_sub(a.max(heard))).sum();
        if count < LID_MIN_SPEECH || fresh < LID_FRESH_SPEECH {
            return None;
        }
        self.heard_through = from + end as u64;
        Some(count)
    }

    fn detect(&mut self, model: &lid::Model, buf_base: u64, buf: &[f32]) -> Option<(String, f32, f32)> {
        let from = self.window_start(buf_base, buf_base + buf.len() as u64)?;
        let audio = &buf[(from - buf_base) as usize..];
        let ranges = model.speech_ranges(audio)?;
        let count = self.fresh_speech(from, &ranges)?;
        // Use the VAD ranges we already have rather than having Model::detect run VAD again.
        let mut speech = Vec::with_capacity(count);
        for (a, b) in ranges {
            speech.extend_from_slice(&audio[a..b]);
        }
        let probs = model.predict_parallel(&speech, lid::Mode::Fast);
        let (lang, p) = model.languages().iter()
            .zip(model.restrict(&probs, &LID_CANDIDATES))
            .filter(|(lang, _)| LID_CANDIDATES.contains(&lang.as_str()))
            .max_by(|a, b| a.1.total_cmp(&b.1))?;
        Some((lang.clone(), p, count as f32 / RATE as f32))
    }

    fn should_switch(&mut self, active: &str, guess: &str, p: f32) -> bool {
        let alternate = guess != active && p >= LID_REPEAT;
        let switch = alternate && (p >= LID_STRONG || self.alternate);
        self.alternate = alternate;
        switch
    }
}

pub fn spawn(models: PathBuf, threads: usize, rx: Receiver<AsrMsg>, tx: Sender<BgMsg>) {
    std::thread::Builder::new()
        .name("j2e-asr".into())
        .stack_size(8 << 20)
        .spawn(move || {
            let tx2 = tx.clone();
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run(models, threads, rx, tx)
            }));
            if r.is_err() {
                let _ = tx2.send(BgMsg::Fatal(
                    "speech worker panicked — see panic.log".into(),
                ));
            }
        })
        .expect("spawn asr thread");
}

fn run(dir: PathBuf, threads: usize, rx: Receiver<AsrMsg>, tx: Sender<BgMsg>) {
    let _ = tx.send(BgMsg::Status("Loading models…".into()));
    let vad_path = dir.join("silero_vad.onnx");
    let vad_bytes = match std::fs::read(&vad_path) {
        Ok(b) => b,
        Err(e) => {
            let _ = tx.send(BgMsg::Fatal(format!("vad {}: {e}", vad_path.display())));
            return;
        }
    };
    let load = |name: &str| -> Result<Models, String> {
        let p = dir.join(name);
        Models::load_file(&p, &vad_path).map_err(|e| format!("{}: {e}", p.display()))
    };
    let mut ja = match load("ja.tzf") {
        Ok(m) => m,
        Err(e) => {
            let _ = tx.send(BgMsg::Fatal(e));
            return;
        }
    };
    let mut en = match load("en-es-it-pt.tzf") {
        Ok(m) => m,
        Err(e) => {
            let _ = tx.send(BgMsg::Fatal(e));
            return;
        }
    };
    let mut lidm = match lid::Model::from_file(dir.join("tinylid.bin")) {
        Ok(m) => m,
        Err(e) => {
            let _ = tx.send(BgMsg::Fatal(format!("tinylid.bin: {e}")));
            return;
        }
    };
    if let Err(e) = lidm.set_vad(&vad_bytes) {
        let _ = tx.send(BgMsg::Fatal(format!("tinylid vad: {e}")));
        return;
    }
    ja.set_threads(threads);
    en.set_threads(threads);
    lidm.set_threads(threads);
    let langs: String = format!("ja:[{}] en:[{}]", ja.langs().join(","), en.langs().join(","));
    let _ = tx.send(BgMsg::Ready(langs.clone()));

    let t0 = Instant::now();
    let clock = move || t0.elapsed().as_secs_f64();
    let open_session = |lang: &str, beam| {
        let opt = Options { clock: Some(Box::new(clock)), beam, ..Options::default() };
        Session::new(if lang == "en" { &en } else { &ja }, lang, opt)
    };

    let mut sess: Option<Session> = None;
    let mut cur_epoch: u64 = 0;
    let mut cur_lang = String::new();
    let mut beam = 4usize;
    let mut buf: Vec<f32> = Vec::new(); // most recent audio (≤ KEEP_SECS)
    let mut lang_probe = None;
    // sample positions (absolute, since Start) for speaker slicing
    let spk_model = match SpeakerModel::load(
        &dir.join("campplus_zh_en.onnx"),
        &crate::find_ort_dll(&dir.join("..").join("bin")),
        2,
    ) {
        Ok(m) => Some(m),
        Err(e) => {
            let _ = tx.send(BgMsg::Status(format!("Speaker labels off: {e}")));
            None
        }
    };
    let mut lab = Lab {
        model: spk_model,
        tr: Tracker::new(),
        buf_base: 0,
        total: 0,
        frozen_end: 0,
        draft_from: None,
    };
    let mut sess_base: u64 = 0;

    loop {
        let msg = if lab.draft_from.is_some() {
            match rx.recv_timeout(DRAFT_IDLE) {
                Ok(msg) => Some(msg),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            let Ok(msg) = rx.recv() else { break };
            Some(msg)
        };
        let idle = msg.is_none();
        match msg {
            Some(AsrMsg::Start { beam: b, mode: m, start_lang, epoch }) => {
                beam = b.max(1);
                cur_epoch = epoch;
                cur_lang = open_lang(m, &start_lang);
                match open_session(&cur_lang, beam) {
                    Ok(s) => {
                        sess = Some(s);
                        buf.clear();
                        lab.buf_base = 0;
                        lab.total = 0;
                        lab.tr.reset();
                        lab.frozen_end = 0;
                        lab.draft_from = None;
                        sess_base = 0;
                        lang_probe = (m == LangMode::Auto).then(|| LanguageProbe::new(0));
                        let _ = tx.send(BgMsg::Asr(AsrUi::Lang {
                            lang: cur_lang.clone(),
                            guess: cur_lang.clone(),
                            p: 0.0,
                            speech_s: 0.0,
                            sure: false,
                            reset: false,
                        }));
                        let _ = tx.send(BgMsg::Status(format!(
                            "Listening · {} · beam {}",
                            cur_lang, beam
                        )));
                    }
                    Err(e) => {
                        let _ = tx.send(BgMsg::Status(format!("session error: {e}")));
                    }
                }
            }
            Some(AsrMsg::SetLanguage { mode, epoch }) => {
                let Some(s) = sess.as_mut().filter(|_| epoch == cur_epoch) else { continue };
                let change = mode.forced().filter(|&lang| lang != cur_lang.as_str());
                if let Some(lang) = change {
                    match open_session(lang, beam) {
                        Ok(next) => {
                            *s = next;
                            cur_lang = lang.into();
                        }
                        Err(e) => {
                            let _ = tx.send(BgMsg::Fatal(format!("Language change not applied: {e}")));
                            continue;
                        }
                    }
                }

                // Returning to Auto needs fresh speech; forcing either language stops probing.
                lang_probe = (mode == LangMode::Auto).then(|| LanguageProbe::new(lab.total));
                let _ = tx.send(BgMsg::Asr(AsrUi::Lang {
                    lang: cur_lang.clone(),
                    guess: cur_lang.clone(),
                    p: 0.0,
                    speech_s: 0.0,
                    sure: mode != LangMode::Auto,
                    reset: change.is_some(),
                }));
                let active = cur_lang.to_uppercase();
                let status = if mode == LangMode::Auto {
                    format!("Language: AUTO · {active} active")
                } else {
                    format!("Language: {active} · manual")
                };
                let _ = tx.send(BgMsg::Status(status));
                if change.is_some() {
                    sess_base = lab.replay_unfinalized(s, &tx, &buf, &cur_lang);
                }
            }
            Some(AsrMsg::End { epoch }) => {
                // a stale end (previous capture session) must not stop the running one
                if epoch != cur_epoch {
                    continue;
                }
                if let Some(mut s) = sess.take() {
                    let ev = s.finish();
                    lab.route(ev, &tx, sess_base, &buf, &cur_lang);
                }
                lab.draft_from = None;
                let _ = tx.send(BgMsg::Asr(AsrUi::Stopped { epoch }));
            }
            Some(AsrMsg::Audio(x)) => {
                // level meter
                let mut e = 0f32;
                for &v in &x {
                    e += v * v;
                }
                let rms = (e / x.len().max(1) as f32).sqrt();
                let db = 20.0 * (rms + 1e-9).log10();
                let _ = tx.send(BgMsg::Level(((db + 60.0) / 60.0).clamp(0.0, 1.0)));

                // keep the recent-audio window first, so speaker slices see this chunk
                buf.extend_from_slice(&x);
                lab.total += x.len() as u64;
                let cap = KEEP_SECS * RATE;
                if buf.len() > cap {
                    let cut = buf.len() - cap;
                    buf.drain(..cut);
                    lab.buf_base += cut as u64;
                }

                let Some(s) = sess.as_mut() else { continue };
                // Probe before decoding this block, so confirmed new-language audio is not first
                // committed by the old recognizer. Replay includes this block; never push it twice.
                if let Some(probe) = lang_probe.as_mut()
                    && let Some((guess, p, speech_s)) = probe.detect(&lidm, lab.buf_base, &buf)
                {
                    if probe.should_switch(&cur_lang, &guess, p) {
                        match open_session(&guess, beam) {
                            Ok(mut ns) => {
                                cur_lang = guess.clone();
                                let _ = tx.send(BgMsg::Asr(AsrUi::Lang {
                                    lang: cur_lang.clone(), guess, p, speech_s, sure: true, reset: true,
                                }));
                                let _ = tx.send(BgMsg::Status(format!("Language → {}", cur_lang.to_uppercase())));
                                sess_base = lab.replay_unfinalized(&mut ns, &tx, &buf, &cur_lang);
                                *s = ns;
                                // Only subsequent speech can vote to switch back, not old mixed windows.
                                *probe = LanguageProbe::new(lab.total);
                                continue;
                            }
                            Err(e) => {
                                let _ = tx.send(BgMsg::Status(format!("switch error: {e}")));
                            }
                        }
                    }
                    let _ = tx.send(BgMsg::Asr(AsrUi::Lang {
                        lang: cur_lang.clone(),
                        sure: guess == cur_lang && p >= LID_REPEAT,
                        guess, p, speech_s, reset: false,
                    }));
                }

                let ev = s.push(&x);
                lab.route(ev, &tx, sess_base, &buf, &cur_lang);
            }
            None => {}
        }

        if (idle || lab.draft_is_due()) && let Some(s) = sess.as_mut() {
            match open_session(&cur_lang, beam) {
                Ok(next) => {
                    lab.route(s.finish(), &tx, sess_base, &buf, &cur_lang);
                    *s = next;
                    // Continue at the next input sample. Replaying here could duplicate the last
                    // turn; the language probe and speaker tracker keep their capture-wide state.
                    sess_base = lab.total;
                    lab.frozen_end = lab.total;
                    lab.draft_from = None;
                }
                Err(e) => {
                    lab.draft_from = None;
                    let _ = tx.send(BgMsg::Status(format!("Caption finalization error: {e}")));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    fn mk(parts: &[(&str, f32)]) -> Vec<tinyasr::Word> {
        parts
            .iter()
            .map(|(t, e)| tinyasr::Word {
                text: t.to_string(),
                start: e - 1.0,
                end: *e,
                join: true,
            })
            .collect()
    }

    fn new_lab() -> Lab {
        Lab { model: None, tr: Tracker::new(), buf_base: 0, total: 0, frozen_end: 0, draft_from: None }
    }

    #[test]
    fn unpunctuated_draft_hits_the_deadline_even_if_recognition_revises_its_start() {
        let (tx, _rx) = channel();
        let mut lab = new_lab();
        lab.total = (2 * RATE) as u64;
        lab.route(vec![Event::Partial { open: mk(&[("話の途中", 2.0)]), tail: vec![] }], &tx, 0, &[], "ja");
        assert!(!lab.draft_is_due());
        lab.total = (7 * RATE) as u64;
        lab.route(vec![Event::Partial { open: mk(&[("話が続いている", 6.0)]), tail: vec![] }], &tx, 0, &[], "ja");
        assert!(lab.draft_is_due());
        lab.route(vec![Event::Commit(mk(&[("話が続いている", 6.0)]))], &tx, 0, &[], "ja");
        assert!(!lab.draft_is_due(), "a normal commit cancels the deadline");
    }

    #[test]
    fn a_commit_after_rollover_keeps_capture_timestamps() {
        let (tx, rx) = channel();
        let mut lab = new_lab();
        let base = (6 * RATE) as u64;
        lab.total = (9 * RATE) as u64;
        lab.frozen_end = base;
        lab.route(vec![Event::Commit(mk(&[("続き", 2.0)]))], &tx, base, &[], "ja");
        let Ok(BgMsg::Asr(AsrUi::Commit { words, .. })) = rx.try_recv() else { panic!("expected a commit") };
        assert_eq!((words[0].start, words[0].end), (7.0, 8.0));
        assert_eq!(lab.frozen_end, (8 * RATE) as u64);
    }

    /// The ticker draft is the whole open region: the re-decode's `open` plus the stream's `tail`.
    /// Nothing is hidden behind a prefix that already reached the transcript.
    #[test]
    fn draft_is_the_whole_open_region_including_the_stream_tail() {
        let open = mk(&[("会議は", 1.0)]);
        assert_eq!(draft_text(&open, &[], "ja"), "会議は");
        let tail = mk(&[("三時からです。", 2.0)]);
        assert_eq!(
            draft_text(&open, &tail, "ja"),
            "会議は三時からです。"
        );
    }

    #[test]
    fn long_draft_is_capped_to_last_80_chars() {
        let long: String = "あ".repeat(100);
        let live = draft_text(&mk(&[(&long, 4.0)]), &[], "ja");
        assert!(live.starts_with('…'));
        assert_eq!(live.chars().count(), 80);
    }

    /// English drafts keep word boundaries and decimals intact.
    #[test]
    fn english_draft_keeps_words_and_decimals_intact() {
        let w = |t: &str, j: bool| tinyasr::Word {
            text: t.to_string(),
            start: 0.0,
            end: 0.5,
            join: j,
        };
        let o = vec![w("The", true), w("2.5", false), w("mm", false)];
        assert_eq!(draft_text(&o, &[], "en"), "The 2.5 mm");
    }

    /// A commit is final: it goes through whole, never trimmed against what the ticker showed.
    #[test]
    fn commit_is_forwarded_whole() {
        let (tx, rx) = channel();
        let mut lab = new_lab();
        lab.route(
            vec![Event::Commit(mk(&[
                ("会議は", 1.0),
                ("四時からです。", 2.0),
            ]))],
            &tx,
            0,
            &[],
            "ja",
        );
        match rx.try_recv() {
            Ok(BgMsg::Asr(AsrUi::Commit { words, .. })) => {
                assert_eq!(words.len(), 2, "every committed word must arrive");
                assert_eq!(words[0].text, "会議は");
                assert_eq!(words[1].text, "四時からです。");
            }
            _ => panic!("commit must be forwarded whole"),
        }
        lab.route(vec![Event::Commit(vec![])], &tx, 0, &[], "ja");
        assert!(rx.try_recv().is_err(), "an empty commit sends nothing");
    }

    /// Caption events carry the language of the session they came out of, so the UI never derives
    /// a line's language (or its translation decision) from the language probe.
    #[test]
    fn caption_events_carry_the_recognizer_language() {
        let (tx, rx) = channel();
        let mut lab = new_lab();
        lab.route(
            vec![Event::Partial { open: mk(&[("会議は", 1.0)]), tail: vec![] }],
            &tx,
            0,
            &[],
            "ja",
        );
        match rx.try_recv() {
            Ok(BgMsg::Asr(AsrUi::Partial { lang, .. })) => assert_eq!(lang, "ja"),
            _ => panic!("partial must carry the session language"),
        }
        lab.route(vec![Event::Commit(mk(&[("hello", 1.0)]))], &tx, 0, &[], "en");
        match rx.try_recv() {
            Ok(BgMsg::Asr(AsrUi::Commit { lang, .. })) => assert_eq!(lang, "en"),
            _ => panic!("commit must carry the session language"),
        }
    }

    /// A commit freezes the audio it covers; a switch replays only audio after it (bounded to the
    /// kept window and to what has arrived), so an already-finalized prefix is never re-decoded.
    #[test]
    fn switch_replays_only_unfrozen_audio() {
        let (tx, _rx) = channel();
        let mut lab = new_lab();
        // 2 s of audio, a commit covering the first 1.5 s
        lab.total = 2 * RATE as u64;
        lab.route(vec![Event::Commit(mk(&[("会議は", 1.5)]))], &tx, 0, &[], "ja");
        assert_eq!(lab.frozen_end, (1.5 * RATE as f32) as u64);
        assert_eq!(
            replay_start(lab.frozen_end, lab.buf_base, lab.total),
            (1.5 * RATE as f32) as u64,
            "replay starts where the finalized audio ends"
        );
        // nothing committed yet: the kept window is replayed
        assert_eq!(replay_start(0, 1_000, 5_000), 1_000);
        // frozen prefix already dropped from the buffer: never look before the kept audio
        assert_eq!(replay_start(100, 1_000, 5_000), 1_000);
        // nothing new arrived: empty replay, never past the newest sample
        assert_eq!(replay_start(9_000, 0, 5_000), 5_000);
    }

    #[test]
    fn auto_keeps_probing_and_switches_both_ways_after_startup() {
        let second = RATE as u64;
        let mut probe = LanguageProbe::new(0);
        for at in (1..=90).map(|s| s * second) {
            let base = at.saturating_sub(KEEP_SECS as u64 * second);
            let from = probe.window_start(base, at).unwrap();
            assert_eq!(from, at.saturating_sub(LID_WINDOW));
            assert!(probe.fresh_speech(from, &[(0, (at - from) as usize)]).is_some());
            assert!(!probe.should_switch("en", "en", 0.96));
        }
        for s in 91..=92 {
            let at = s * second;
            let from = probe.window_start(at - KEEP_SECS as u64 * second, at).unwrap();
            assert!(probe.fresh_speech(from, &[(0, LID_WINDOW as usize)]).is_some());
            assert_eq!(probe.should_switch("en", "ja", 0.69), s == 92);
        }
        probe = LanguageProbe::new(92 * second);
        assert_eq!(probe.window_start(32 * second, 92 * second), None);
        assert_eq!(probe.window_start(33 * second, 93 * second), Some(92 * second));
        assert!(probe.fresh_speech(92 * second, &[(0, RATE)]).is_some());
        assert!(probe.should_switch("ja", "en", 0.91));
    }

    #[test]
    fn a_hedge_or_stale_speech_cannot_confirm_a_switch() {
        let mut probe = LanguageProbe::new(0);
        assert_eq!(probe.fresh_speech(0, &[(0, RATE / 2)]), None);
        assert!(probe.fresh_speech(0, &[(0, RATE)]).is_some());
        assert!(!probe.should_switch("en", "ja", 0.69));
        // A little extra VAD padding, but still the same past speech.
        assert_eq!(probe.fresh_speech(0, &[(0, RATE + RATE / 5)]), None);
        assert_eq!(probe.fresh_speech(LID_WINDOW, &[]), None);
        // Silence cleared the previous vote; a moderate guess alone still does not flip.
        assert!(probe.fresh_speech(LID_WINDOW, &[(0, RATE)]).is_some());
        assert!(!probe.should_switch("en", "ja", 0.69));
        assert!(!probe.should_switch("en", "ja", 0.48));
        assert!(!probe.should_switch("en", "ja", 0.69));
    }

    /// Forced ja/en picks the language at once and skips the probe; auto keeps the remembered one.
    #[test]
    fn forced_mode_bypasses_the_probe() {
        assert_eq!(open_lang(LangMode::Ja, "en"), "ja");
        assert_eq!(open_lang(LangMode::En, "ja"), "en");
        assert_eq!(open_lang(LangMode::Auto, "en"), "en");
        assert_eq!(open_lang(LangMode::Auto, ""), "ja");
        assert_eq!(LangMode::Ja.forced(), Some("ja"));
        assert_eq!(LangMode::En.forced(), Some("en"));
        assert_eq!(LangMode::Auto.forced(), None);
    }

    /// Deterministic feed through the worker's own routing into the App (not hand-built UI events):
    /// a wrong draft number revised at commit leaves only the final number, and a short
    /// unpunctuated commit becomes a transcript entry (one row) at once.
    #[test]
    fn draft_revision_and_short_commit_land_once_in_the_transcript() {
        let (mut app, mt_rx) = crate::App::new_test();
        app.cur_lang = "ja".into();
        app.trans_on = true;
        let st = crate::store::Store::open(std::path::Path::new(":memory:")).unwrap();
        let sid = st.new_session("ja").unwrap();
        app.store = Some(st);
        app.session_id = Some(sid);
        let (tx, rx) = channel::<BgMsg>();
        app.bg_rx = rx;
        let mut lab = new_lab();

        // draft: the re-decode says 三時 (wrong), the stream tail already has the phrase end
        lab.route(
            vec![Event::Partial {
                open: mk(&[("会議は", 1.0)]),
                tail: mk(&[("三時からです。", 2.0)]),
            }],
            &tx,
            0,
            &[],
            "ja",
        );
        app.drain_msgs();
        assert_eq!(
            app.live_src,
            "会議は三時からです。",
            "the ticker shows the whole open region"
        );
        assert!(app.lines.is_empty(), "a draft is never a transcript line");

        // commit: tinyasr revises 三時 → 四時 and finalises
        lab.route(
            vec![Event::Commit(mk(&[
                ("会議は", 1.0),
                ("四時からです。", 2.0),
            ]))],
            &tx,
            0,
            &[],
            "ja",
        );
        app.drain_msgs();
        assert_eq!(app.lines.len(), 1);
        assert_eq!(app.lines[0].src, "会議は四時からです。");
        assert!(
            !app.lines[0].src.contains("三時"),
            "the wrong draft number must not survive the commit"
        );
        assert!(app.live_src.is_empty(), "the draft is retired by the commit");

        // a short unpunctuated commit is a transcript entry at once — no second sentence needed
        lab.route(vec![Event::Commit(mk(&[("明日は", 3.0)]))], &tx, 0, &[], "ja");
        app.drain_msgs();
        assert_eq!(app.lines.len(), 2);
        assert_eq!(app.lines[1].src, "明日は");

        // each commit is persisted exactly once, with its final text
        let rows: Vec<String> = app
            .store
            .as_ref()
            .unwrap()
            .history(None)
            .into_iter()
            .map(|r| r.src)
            .collect();
        assert_eq!(
            rows,
            vec![
                "会議は四時からです。".to_string(),
                "明日は".to_string()
            ]
        );

        // ... and each got exactly one final (beam 4) translation; live drafts use beam 1
        let mut finals = Vec::new();
        while let Ok(crate::mt::MtReq::Translate { id, beam, .. }) = mt_rx.try_recv() {
            if id != 0 {
                finals.push(beam);
            }
        }
        assert_eq!(finals, vec![4, 4]);
    }
}
