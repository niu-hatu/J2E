//! Speaker identification with a small learned embedding model (CAM++ int8-free ONNX, 28 MB).
//!
//! Model: `campplus_zh_en.onnx` = `3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx`
//! (3D-Speaker / ModelScope `iic/speech_campplus_sv_zh_en_16k-common_advanced`, Apache-2.0),
//! released by sherpa-onnx; 192-d embedding. Metadata: `feature_normalize_type = global-mean`,
//! `sample_rate = 16000`, `normalize_samples = 1`.
//!
//! Preprocessing matches sherpa-onnx's general `SpeakerEmbeddingExtractorGeneralImpl`:
//! 80-bin Kaldi log-mel (25 ms Povey window / 10 ms hop, `snip_edges=false`, DC removed,
//! pre-emphasis 0.97, 20–7600 Hz — the same fbank kernel as tinyasr, Apache-2.0) → subtract the
//! per-bin mean over the utterance → ONNX `x[1,T,80]` → `embedding[1,192]` (L2-normalised).
//!
//! Clustering: online cosine clusters (`JOIN_SIM`), at most 6 speakers, 1-based numbers.
use std::ffi::CString;
use std::path::Path;

use crate::ort::{DT_FLOAT, Ort};

const BINS: usize = 80;
const LEN: usize = 400;
const SHIFT: usize = 160;
const FFT: usize = 512;
const MAX_SPEAKERS: usize = 6;

/// Memorable labels for speaker clusters (Pokémon names, gen-1 favourites first). Display only —
/// the cluster id is what is stored in the database.
pub const SPEAKER_NAMES: [&str; 24] = [
    "Pikachu", "Bulbasaur", "Charmander", "Squirtle", "Jigglypuff", "Meowth",
    "Psyduck", "Snorlax", "Eevee", "Gengar", "Dragonite", "Mewtwo",
    "Charizard", "Blastoise", "Venusaur", "Raichu", "Togepi", "Magikarp",
    "Ditto", "Onix", "Lapras", "Arcanine", "Alakazam", "Machamp",
];

/// 1-based cluster id → display name ("" for unknown = 0).
pub fn speaker_name(id: usize) -> &'static str {
    if id == 0 {
        ""
    } else {
        SPEAKER_NAMES[(id - 1) % SPEAKER_NAMES.len()]
    }
}
const MIN_FRAMES: usize = 12;
/// Cosine similarity above which an utterance joins an existing speaker cluster (CAM++ embeddings:
/// same speaker typically ≥ 0.6, different speakers ≤ 0.35).
const JOIN_SIM: f32 = 0.50;

struct Mel {
    first: usize,
    w: Vec<f32>,
}

/// 80-bin Kaldi log-mel fbank (25 ms / 10 ms, Povey window, snip_edges=false).
pub struct Fbank {
    window: Vec<f32>,
    mel: Vec<Mel>,
    tw: Vec<(f32, f32)>,
}

fn mel_scale(f: f64) -> f64 {
    1127.0 * (1.0 + f / 700.0).ln()
}

impl Fbank {
    pub fn new() -> Fbank {
        let window: Vec<f32> = (0..LEN)
            .map(|i| {
                (0.5 - 0.5 * (2.0 * std::f32::consts::PI as f64 * i as f64 / (LEN - 1) as f64).cos())
                    .powf(0.85) as f32
            })
            .collect();
        let (lo, hi) = (mel_scale(20.0), mel_scale(8000.0 - 400.0));
        let delta = (hi - lo) / (BINS + 1) as f64;
        let mel = (0..BINS)
            .map(|b| {
                let (l, c, r) = (lo + b as f64 * delta, lo + (b + 1) as f64 * delta, lo + (b + 2) as f64 * delta);
                let mut first = usize::MAX;
                let mut w = Vec::new();
                for i in 0..FFT / 2 {
                    let m = mel_scale(i as f64 * 16000.0 / FFT as f64);
                    if m > l && m < r {
                        if first == usize::MAX {
                            first = i;
                        }
                        w.push(if m <= c { (m - l) / (c - l) } else { (r - m) / (r - c) } as f32);
                    }
                }
                Mel { first, w }
            })
            .collect();
        let tw = (0..FFT / 2)
            .map(|k| {
                let a = -2.0 * core::f64::consts::PI * k as f64 / FFT as f64;
                (a.cos() as f32, a.sin() as f32)
            })
            .collect();
        Fbank { window, mel, tw }
    }

    fn frame(&self, x: &[f32], i: usize, out: &mut [f32]) {
        let n = x.len() as isize;
        if n == 0 {
            out.fill(0.0);
            return;
        }
        let start = (i * SHIFT) as isize + (SHIFT / 2) as isize - (LEN / 2) as isize;
        let mut w = [0f32; LEN];
        if start >= 0 && (start as usize + LEN) <= x.len() {
            w.copy_from_slice(&x[start as usize..start as usize + LEN]);
        } else {
            for (j, v) in w.iter_mut().enumerate() {
                let mut s = start + j as isize;
                while s < 0 || s >= n {
                    s = if s < 0 { -s - 1 } else { 2 * n - 1 - s };
                }
                *v = x[s as usize];
            }
        }
        let mean = w.iter().sum::<f32>() / LEN as f32;
        w.iter_mut().for_each(|v| *v -= mean);
        for j in (1..LEN).rev() {
            w[j] -= 0.97 * w[j - 1];
        }
        w[0] -= 0.97 * w[0];
        const H: usize = FFT / 2;
        let mut re = [0f32; H];
        let mut im = [0f32; H];
        for k in 0..LEN / 2 {
            re[k] = w[2 * k] * self.window[2 * k];
            im[k] = w[2 * k + 1] * self.window[2 * k + 1];
        }
        self.fft_half(&mut re, &mut im);
        let mut pow = [0f32; H];
        let x0 = re[0] + im[0];
        pow[0] = x0 * x0;
        for k in 1..H / 2 {
            let nk = H - k;
            let (zr, zi) = (re[k], im[k]);
            let (znr, zni) = (re[nk], im[nk]);
            let (er, ei) = (0.5 * (zr + znr), 0.5 * (zi - zni));
            let (or, oi) = (0.5 * (zi + zni), 0.5 * (znr - zr));
            let (c, s) = self.tw[k];
            let (tr, ti) = (or * c - oi * s, or * s + oi * c);
            let (ar, ai) = (er + tr, ei + ti);
            let (br, bi) = (er - tr, ti - ei);
            pow[k] = ar * ar + ai * ai;
            pow[nk] = br * br + bi * bi;
        }
        let q = H / 2;
        pow[q] = re[q] * re[q] + im[q] * im[q];
        for (o, m) in out.iter_mut().zip(&self.mel) {
            let e: f32 = m.w.iter().zip(&pow[m.first..]).map(|(a, b)| a * b).sum();
            *o = e.max(f32::EPSILON).ln();
        }
    }

    fn fft_half(&self, re: &mut [f32; FFT / 2], im: &mut [f32; FFT / 2]) {
        const H: usize = FFT / 2;
        let mut j = 0;
        for i in 1..H {
            let mut bit = H >> 1;
            while j & bit != 0 {
                j ^= bit;
                bit >>= 1;
            }
            j |= bit;
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let mut len = 2;
        while len <= H {
            let step = FFT / len;
            for s in (0..H).step_by(len) {
                for k in 0..len / 2 {
                    let (c, d) = self.tw[k * step];
                    let (a, b) = (s + k, s + k + len / 2);
                    let (xr, xi) = (re[b] * c - im[b] * d, re[b] * d + im[b] * c);
                    re[b] = re[a] - xr;
                    im[b] = im[a] - xi;
                    re[a] += xr;
                    im[a] += xi;
                }
            }
            len <<= 1;
        }
    }

    /// All frames of `x` as a flat `[T, 80]` log-mel matrix (snip_edges=false, centred frames).
    fn frames(&self, x: &[f32]) -> Vec<f32> {
        let t = (x.len() + SHIFT / 2) / SHIFT;
        let mut out = vec![0f32; t * BINS];
        let mut mel = vec![0f32; BINS];
        for i in 0..t {
            self.frame(x, i, &mut mel);
            out[i * BINS..(i + 1) * BINS].copy_from_slice(&mel);
        }
        out
    }
}

/// Loading failures are reported once; `None` disables speaker labels for the session.
pub struct SpeakerModel {
    ort: Ort,
    sess: *mut std::ffi::c_void,
    name_in: CString,
    name_out: CString,
    fbank: Fbank,
}

unsafe impl Send for SpeakerModel {}

impl SpeakerModel {
    pub fn load(model_path: &Path, dll: &Path, threads: i32) -> Result<SpeakerModel, String> {
        if !model_path.is_file() {
            return Err(format!("{}: speaker model missing", model_path.display()));
        }
        let ort = Ort::load(dll)?;
        let sess = ort.session(model_path, threads.max(1))?;
        Ok(SpeakerModel {
            ort,
            sess,
            name_in: CString::new("x").unwrap(),
            name_out: CString::new("embedding").unwrap(),
            fbank: Fbank::new(),
        })
    }

    /// 192-d L2-normalised speaker embedding for 16 kHz mono audio, or `None` when too short.
    pub fn embed(&self, x: &[f32]) -> Option<Vec<f32>> {
        let t = (x.len() + SHIFT / 2) / SHIFT;
        if t < MIN_FRAMES {
            return None;
        }
        let mut feat = self.fbank.frames(x); // [t, 80]
        // global-mean normalisation (sherpa-onnx feature_normalize_type = global-mean)
        let mut mean = [0f32; BINS];
        for f in 0..t {
            for b in 0..BINS {
                mean[b] += feat[f * BINS + b];
            }
        }
        for b in mean.iter_mut() {
            *b /= t as f32;
        }
        for f in 0..t {
            for b in 0..BINS {
                feat[f * BINS + b] -= mean[b];
            }
        }
        let v = unsafe {
            self.ort
                .tensor(feat.as_mut_ptr(), feat.len() * 4, &[1, t as i64, BINS as i64], DT_FLOAT)
                .ok()?
        };
        let outs = unsafe {
            self.ort
                .run(
                    self.sess,
                    &[(self.name_in.as_ptr(), v.as_ptr())],
                    &[self.name_out.as_ptr()],
                )
                .ok()?
        };
        let res = unsafe { self.ort.value_f32(&outs[0]).ok().map(|(mut e, _)| {
            let n = e.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
            e.iter_mut().for_each(|x| *x /= n);
            e
        }) };
        self.ort.free(v);
        for o in outs {
            self.ort.free(o);
        }
        res
    }
}

impl Drop for SpeakerModel {
    fn drop(&mut self) {
        self.ort.release_session(self.sess);
    }
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Online speaker clustering: `assign` returns a 1-based speaker number and the matched similarity.
pub struct Tracker {
    centroids: Vec<Vec<f32>>,
}

impl Tracker {
    pub fn new() -> Tracker {
        Tracker { centroids: Vec::new() }
    }

    pub fn reset(&mut self) {
        self.centroids.clear();
    }

    /// Highest similarity to any existing cluster (None when empty).
    pub fn best(&self, emb: &[f32]) -> Option<f32> {
        self.centroids
            .iter()
            .map(|c| dot(c, emb))
            .fold(None, |m, v| Some(match m {
                Some(x) => f32::max(x, v),
                None => v,
            }))
    }

    pub fn assign(&mut self, emb: &[f32]) -> (usize, f32) {
        let mut best = (0usize, -1f32);
        for (i, c) in self.centroids.iter().enumerate() {
            let s = dot(c, emb);
            if s > best.1 {
                best = (i, s);
            }
        }
        if best.1 >= JOIN_SIM {
            // nudge the centroid towards the new sample and renormalise
            let c = &mut self.centroids[best.0];
            for (ci, &e) in c.iter_mut().zip(emb) {
                *ci = 0.85 * *ci + 0.15 * e;
            }
            let n = dot(c, c).sqrt().max(1e-9);
            c.iter_mut().for_each(|x| *x /= n);
            return (best.0 + 1, best.1);
        }
        if self.centroids.len() < MAX_SPEAKERS {
            self.centroids.push(emb.to_vec());
            return (self.centroids.len(), 0.0);
        }
        (best.0 + 1, best.1)
    }
}

impl Default for Tracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Convenience for the CLI self-test: load the model from the standard models dir.
pub fn load_default() -> Result<SpeakerModel, String> {
    let dir = crate::models_dir();
    let dll = crate::find_ort_dll(&crate::data_dir().join("bin"));
    SpeakerModel::load(&dir.join("campplus_zh_en.onnx"), &dll, 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_groups_close_vectors() {
        let a = vec![1.0f32, 0.0, 0.0];
        let b = vec![0.99f32, 0.1, 0.0];
        let c = vec![0.0f32, 1.0, 0.0];
        let nb = |v: &[f32]| {
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            v.iter().map(|x| x / n).collect::<Vec<f32>>()
        };
        let (a, b, c) = (nb(&a), nb(&b), nb(&c));
        let mut tr = Tracker::new();
        assert_eq!(tr.assign(&a).0, 1);
        assert_eq!(tr.assign(&b).0, 1);
        assert_eq!(tr.assign(&c).0, 2);
    }
}
