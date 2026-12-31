//! WASAPI loopback capture (system audio output) → 16 kHz mono f32 chunks.
//!
//! Primary path: ask WASAPI for 16 kHz mono float32 directly (`AUTOCONVERTPCM | SRC_DEFAULT_QUALITY`).
//! Fallback: take the endpoint mix format and convert (downmix + linear resample) in place.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, SyncSender, TrySendError, sync_channel};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient,
    IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};

use crate::BgMsg;
use crate::asr::AsrMsg;

pub struct Capture {
    pub stop: Arc<AtomicBool>,
    pub join: Option<std::thread::JoinHandle<()>>,
}

impl Capture {
    /// Ask the capture thread to stop and flush its buffered audio. Non-blocking: the thread ends
    /// the ASR stream itself (flush → `End`), so the UI never waits on capture or recognition.
    pub fn request_stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// Signal and wait for the capture thread (used on drop / after the final `Stopped`).
    pub fn halt(&mut self) {
        self.request_stop();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }

    /// Wait for the capture thread, but never longer than `limit`: quit must not hang on a wedged
    /// device. A thread that has not finished by then is detached (its handle is dropped), so the
    /// `Drop` that follows has nothing left to join.
    pub fn halt_within(&mut self, limit: Duration) {
        self.request_stop();
        if let Some(j) = self.join.take() {
            let deadline = Instant::now() + limit;
            while !j.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if j.is_finished() {
                let _ = j.join();
            }
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.halt();
    }
}

const FORMAT_16K: &str = "16 kHz mono f32 (auto-convert)";

unsafe fn co_init() {
    unsafe {
        let r = CoInitializeEx(None, COINIT_MULTITHREADED);
        if r == RPC_E_CHANGED_MODE {
            // already initialised in another mode on this thread: OK for WASAPI on an MTA-capable object
        }
    }
}

/// Downmix interleaved frames to mono f32 then resample linearly to 16 kHz.
unsafe fn convert(data: *const u8, frames: usize, fmt: &windows::Win32::Media::Audio::WAVEFORMATEX, tag_ext: u16) -> Vec<f32> {
    let ch = fmt.nChannels.max(1) as usize;
    let rate = fmt.nSamplesPerSec.max(1);
    let bits = fmt.wBitsPerSample;
    let tag = if fmt.wFormatTag == 0xFFFE { tag_ext } else { fmt.wFormatTag };
    let mut mono: Vec<f32> = Vec::with_capacity(frames);
    unsafe {
        let p = data as *const f32;
        match (tag, bits) {
            (3, 32) => {
                for f in 0..frames {
                    let mut e = 0f32;
                    for c in 0..ch {
                        e += *p.add(f * ch + c);
                    }
                    mono.push(e / ch as f32);
                }
            }
            (1, 16) => {
                let p = data as *const i16;
                for f in 0..frames {
                    let mut e = 0f32;
                    for c in 0..ch {
                        e += *p.add(f * ch + c) as f32 / 32768.0;
                    }
                    mono.push(e / ch as f32);
                }
            }
            (1, 32) => {
                let p = data as *const i32;
                for f in 0..frames {
                    let mut e = 0f32;
                    for c in 0..ch {
                        e += *p.add(f * ch + c) as f32 / 2147483648.0;
                    }
                    mono.push(e / ch as f32);
                }
            }
            _ => {
                // unknown layout: silence rather than noise
                mono.resize(frames, 0.0);
            }
        }
    }
    if rate == 16_000 {
        return mono;
    }
    let ratio = rate as f64 / 16_000.0;
    let out_n = ((mono.len() as f64) / ratio).floor() as usize;
    let mut out = Vec::with_capacity(out_n);
    for i in 0..out_n {
        let pos = i as f64 * ratio;
        let i0 = pos.floor() as usize;
        let frac = (pos - i0 as f64) as f32;
        let a = mono.get(i0).copied().unwrap_or(0.0);
        let b = mono.get(i0 + 1).copied().unwrap_or(a);
        out.push(a + (b - a) * frac);
    }
    out
}

/// Why a capture session never opened.
pub enum StartError {
    /// `Start` never reached the worker's queue: no session was opened, so there is nothing to end
    /// and the UI must not announce Listening.
    NotQueued(String),
    /// `Start` was queued but the device never opened: that session has to be ended.
    Device(String),
}

/// Hand the session's `Start` to the ASR worker before any capture thread exists. On this FIFO
/// channel that is what guarantees `Start` precedes this capture's `Audio` and `End`; if the queue
/// is full the caller learns it before anything starts, so it cannot announce Listening for a
/// `Start` that was never accepted.
pub fn begin_session(tx: &SyncSender<AsrMsg>, start: AsrMsg) -> Result<(), String> {
    tx.try_send(start).map_err(|_| "ASR queue full".to_string())
}

/// The capture thread's message contract, free of WASAPI: a pre-ready failure is reported on
/// `ready`, and this stream's `End` is sent only when the stream actually opened — a failed startup
/// sends no orphan `End`.
fn drive_capture<F: FnOnce() -> Result<(), String>>(
    init: F,
    tx: &SyncSender<AsrMsg>,
    ready: &SyncSender<Result<String, String>>,
    epoch: u64,
) {
    let res = init();
    if let Err(e) = &res {
        let _ = ready.send(Err(e.clone()));
    }
    if res.is_ok() {
        // the stream ended (stop requested or device error): tell the ASR worker
        let _ = tx.send(AsrMsg::End { epoch });
    }
}

/// Start capture of the default playback endpoint. Blocks until the stream is initialised.
///
/// `start` is the session's `AsrMsg::Start`: it is queued *before* the capture thread is spawned,
/// so `Start` always precedes this capture's `Audio` and `End`, and its `epoch` tags the stream's
/// `End` so a stale end can never stop a newer session. `bg` carries runtime stream errors to the
/// UI (they end listening instead of looking like silence).
pub fn start_loopback(tx: SyncSender<AsrMsg>, bg: Sender<BgMsg>, start: AsrMsg) -> Result<(Capture, String), StartError> {
    let epoch = match &start {
        AsrMsg::Start { epoch, .. } => *epoch,
        _ => return Err(StartError::NotQueued("start requires AsrMsg::Start".into())),
    };
    begin_session(&tx, start).map_err(StartError::NotQueued)?;
    let (ready_tx, ready_rx) = sync_channel::<Result<String, String>>(1);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_t = stop.clone();
    let join = std::thread::Builder::new()
        .name("j2e-audio".into())
        .spawn(move || unsafe {
            co_init();
            // `Err` here is always a pre-ready (init) failure; stream errors after startup are
            // reported on `bg` by init_and_run itself.
            drive_capture(
                || init_and_run(tx.clone(), stop_t.clone(), &ready_tx, &bg),
                &tx,
                &ready_tx,
                epoch,
            );
        })
        .map_err(|e| StartError::Device(format!("spawn audio thread: {e}")))?;

    match ready_rx.recv() {
        Ok(Ok(desc)) => Ok((Capture { stop, join: Some(join) }, desc)),
        Ok(Err(e)) => {
            stop.store(true, Ordering::Relaxed);
            let _ = join.join();
            Err(StartError::Device(e))
        }
        Err(_) => Err(StartError::Device("audio thread died before init".into())),
    }
}

unsafe fn init_and_run(
    tx: SyncSender<AsrMsg>,
    stop: Arc<AtomicBool>,
    ready: &std::sync::mpsc::SyncSender<Result<String, String>>,
    bg: &Sender<BgMsg>,
) -> Result<(), String> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("MMDeviceEnumerator: {e}"))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| format!("default output endpoint: {e}"))?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("activate audio client: {e}"))?;

        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

        let want = windows::Win32::Media::Audio::WAVEFORMATEX {
            wFormatTag: 3, // IEEE float
            nChannels: 1,
            nSamplesPerSec: 16_000,
            nAvgBytesPerSec: 64_000,
            nBlockAlign: 4,
            wBitsPerSample: 32,
            cbSize: 0,
        };

        let (use_mix, desc, mix_fmt, tag_ext): (bool, String, windows::Win32::Media::Audio::WAVEFORMATEX, u16) =
            match client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &want, None) {
                Ok(()) => {
                    let z = windows::Win32::Media::Audio::WAVEFORMATEX {
                        wFormatTag: 3,
                        nChannels: 1,
                        nSamplesPerSec: 16_000,
                        nAvgBytesPerSec: 64_000,
                        nBlockAlign: 4,
                        wBitsPerSample: 32,
                        cbSize: 0,
                    };
                    (false, FORMAT_16K.to_string(), z, 3u16)
                }
                Err(_) => {
                    // fall back to the endpoint mix format and convert in software
                    let fmt_ptr = client
                        .GetMixFormat()
                        .map_err(|e| format!("GetMixFormat: {e}"))?;
                    let fmt = *fmt_ptr;
                    let tag_ext = if fmt.wFormatTag == 0xFFFE {
                        let ext = fmt_ptr as *const windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE;
                        let g = std::ptr::addr_of!((*ext).SubFormat) as *const u16;
                        *g
                    } else {
                        fmt.wFormatTag
                    };
                    client
                        .Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, 0, 0, fmt_ptr, None)
                        .map_err(|e| format!("loopback init (mix format): {e}"))?;
                    let sr = fmt.nSamplesPerSec;
                    let nch = fmt.nChannels;
                    let wb = fmt.wBitsPerSample;
                    let d = format!("{sr} Hz, {nch} ch, {wb}-bit (mix, converted)");
                    CoTaskMemFree(Some(fmt_ptr as *const _));
                    (true, d, fmt, tag_ext)
                }
            };

        // an endpoint mix format we cannot decode must fail loudly, not turn into constant silence
        if use_mix {
            let tag = if mix_fmt.wFormatTag == 0xFFFE { tag_ext } else { mix_fmt.wFormatTag };
            let bits = mix_fmt.wBitsPerSample;
            if !matches!((tag, bits), (3, 32) | (1, 16) | (1, 32)) {
                return Err(format!("unsupported endpoint mix format: tag {tag}, {bits}-bit"));
            }
        }
        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| format!("GetService capture client: {e}"))?;
        client.Start().map_err(|e| format!("audio start: {e}"))?;
        let _ = ready.send(Ok(desc.clone()));

        // A stream error must be visible and must end listening, never look like silence.
        let fail = |what: &str, e: windows::core::Error| {
            let _ = bg.send(BgMsg::Fatal(format!("Audio capture: {what}: {e}")));
        };

        let mut acc: Vec<f32> = Vec::with_capacity(8192);
        let mut acc_since = Instant::now();
        let mut dropped: usize = 0;
        'stream: while !stop.load(Ordering::Relaxed) {
            let mut packet = match capture.GetNextPacketSize() {
                Ok(n) => n,
                Err(e) => {
                    fail("GetNextPacketSize", e);
                    break 'stream;
                }
            };
            if packet == 0 {
                std::thread::sleep(Duration::from_millis(8));
                packet = match capture.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(e) => {
                        fail("GetNextPacketSize", e);
                        break 'stream;
                    }
                };
            }
            while packet > 0 {
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut nframes: u32 = 0;
                let mut flags: u32 = 0;
                if let Err(e) = capture.GetBuffer(&mut data, &mut nframes, &mut flags, None, None) {
                    fail("GetBuffer", e);
                    break 'stream;
                }
                let n = nframes as usize;
                if n > 0 {
                    if acc.is_empty() {
                        acc_since = Instant::now();
                    }
                    if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                        acc.resize(acc.len() + n, 0.0);
                    } else if use_mix {
                        let v = convert(data as *const u8, n, &mix_fmt, tag_ext);
                        acc.extend_from_slice(&v);
                    } else {
                        let slice = std::slice::from_raw_parts(data as *const f32, n);
                        acc.extend_from_slice(slice);
                    }
                }
                if let Err(e) = capture.ReleaseBuffer(nframes) {
                    fail("ReleaseBuffer", e);
                    break 'stream;
                }
                packet = match capture.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(e) => {
                        fail("GetNextPacketSize", e);
                        break 'stream;
                    }
                };
            }
            // Hand over ~320 ms blocks, including a short tail when playback stops sending packets.
            // A full backlog retains the chunk for retry; excess is dropped *and reported*.
            if acc.len() >= 5120 || (!acc.is_empty() && acc_since.elapsed() >= Duration::from_millis(320)) {
                let out = std::mem::take(&mut acc);
                match tx.try_send(AsrMsg::Audio(out)) {
                    Ok(()) => {}
                    Err(TrySendError::Full(msg)) => {
                        if let AsrMsg::Audio(chunk) = msg {
                            acc = chunk;
                            if acc.len() > 5120 * 4 {
                                let excess = acc.len() - 5120 * 4;
                                acc.drain(..excess);
                                dropped += excess;
                                let secs = dropped as f32 / 16_000.0;
                                let _ = bg.send(BgMsg::Status(format!(
                                    "Audio backlog full — {secs:.1} s of audio dropped (recognizer is behind)"
                                )));
                            }
                        }
                    }
                    Err(TrySendError::Disconnected(_)) => break,
                }
            }
        }
        // flush whatever was captured but not yet handed over — trailing audio is never dropped
        // silently: if the backlog is still full the loss is reported
        if !acc.is_empty() {
            let secs = acc.len() as f32 / 16_000.0;
            match tx.try_send(AsrMsg::Audio(acc)) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    let _ = bg.send(BgMsg::Status(format!(
                        "Audio backlog full — trailing {secs:.1} s of audio dropped"
                    )));
                }
                Err(TrySendError::Disconnected(_)) => {}
            }
        }
        if let Err(e) = client.Stop() {
            fail("Stop", e);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asr::LangMode;

    fn start(epoch: u64) -> AsrMsg {
        AsrMsg::Start { beam: 4, mode: LangMode::Auto, start_lang: "ja".into(), epoch }
    }

    /// The worker's queue order *is* the contract: this capture's `Start` is queued before the
    /// capture thread exists, so it precedes its `Audio` and its `End`; and a capture whose startup
    /// failed sends no `End` at all — no orphan end for a session that never opened.
    #[test]
    fn start_precedes_audio_and_end_and_failed_startup_sends_no_orphan_end() {
        // a stream that opened: Start (queued first) → Audio → End, in that order
        let (tx, rx) = sync_channel::<AsrMsg>(4);
        begin_session(&tx, start(7)).expect("empty queue accepts Start");
        let (ready_tx, _ready_rx) = sync_channel::<Result<String, String>>(1);
        let feed = tx.clone();
        drive_capture(
            || {
                feed.try_send(AsrMsg::Audio(vec![0.0; 4])).unwrap();
                Ok(())
            },
            &tx,
            &ready_tx,
            7,
        );
        let msgs: Vec<AsrMsg> = rx.try_iter().collect();
        assert_eq!(msgs.len(), 3);
        assert!(matches!(msgs[0], AsrMsg::Start { epoch: 7, .. }), "Start is first on the queue");
        assert!(matches!(msgs[1], AsrMsg::Audio(_)), "audio follows Start");
        assert!(matches!(msgs[2], AsrMsg::End { epoch: 7 }), "End is last and carries the epoch");

        // a startup that failed before the stream opened: the failure is reported, no `End` is sent
        let (tx, rx) = sync_channel::<AsrMsg>(4);
        begin_session(&tx, start(8)).expect("empty queue accepts Start");
        let (ready_tx, ready_rx) = sync_channel::<Result<String, String>>(1);
        drive_capture(|| Err("activate audio client: no device".into()), &tx, &ready_tx, 8);
        assert!(matches!(ready_rx.recv(), Ok(Err(_))), "the init failure reaches the caller");
        let msgs: Vec<AsrMsg> = rx.try_iter().collect();
        assert_eq!(msgs.len(), 1, "only the Start: no orphan End");
        assert!(matches!(msgs[0], AsrMsg::Start { epoch: 8, .. }));

        // a full queue rejects Start before anything starts, so Listening can never be announced
        let (tx, rx) = sync_channel::<AsrMsg>(1);
        tx.try_send(AsrMsg::Audio(Vec::new())).unwrap();
        assert!(begin_session(&tx, start(9)).is_err(), "rejected Start is visible to the UI");
        assert_eq!(rx.try_iter().count(), 1, "nothing was queued for the rejected session");
    }
}
