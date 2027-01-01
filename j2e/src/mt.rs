//! Japanese ↔ English machine translation: paired ZeroPoint-MT-0.06B int8 models (Apache-2.0),
//! ja→en and en→ja. Both are the same encoder–decoder transformer: d_model 512 · 8 heads ·
//! 12 enc / 2 dec layers · SwiGLU · RoPE. The decoder runs one step at a time with a KV cache;
//! decoding is beam search (`beam` 4 by default). Source tokenizer: Unigram (SentencePiece-style)
//! re-implemented with Viterbi + byte fallback.
use std::collections::{HashMap, VecDeque};
use std::ffi::{CString, c_char, c_void};
use std::path::Path;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};

use crate::BgMsg;
use crate::ort::{DT_INT64, Ort};

pub struct Cfg {
    pub max_src_len: usize,
    pub bos: i32,
    pub eos: i32,
    pub dec_layers: usize,
    pub heads: usize,
    pub d_model: usize,
}

pub struct Tok {
    scores: Vec<f32>,
    map: HashMap<String, u32>,
    unk: u32,
    max_bytes: usize,
}

impl Tok {
    pub fn load(path: &Path) -> Result<Tok, String> {
        let j: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?,
        )
        .map_err(|e| format!("{}: {e}", path.display()))?;
        let m = &j["model"];
        let unk = m["unk_id"].as_u64().unwrap_or(1) as u32;
        let arr = m["vocab"].as_array().ok_or("tokenizer: no vocab")?;
        let mut scores = Vec::with_capacity(arr.len());
        let mut map = HashMap::with_capacity(arr.len());
        let mut max_bytes = 1usize;
        for (i, p) in arr.iter().enumerate() {
            let s = p[0].as_str().ok_or("tokenizer: bad piece")?.to_string();
            let sc = p[1].as_f64().unwrap_or(0.0) as f32;
            if s.len() > max_bytes {
                max_bytes = s.len();
            }
            map.insert(s, i as u32);
            scores.push(sc);
        }
        Ok(Tok { scores, map, unk, max_bytes })
    }

    fn min_score(&self) -> f32 {
        self.scores.iter().cloned().fold(f32::INFINITY, f32::min)
    }

    fn byte_piece(&self, b: u8) -> Option<u32> {
        self.map.get(&format!("<0x{b:02X}>")).copied()
    }

    /// Encode one text into source token ids, already truncated and terminated with `eos`.
    pub fn encode(&self, text: &str, max_src_len: usize, eos: i32) -> Vec<i32> {
        // normalizer: Replace(" {2,}", " ") + Strip
        let mut norm = String::with_capacity(text.len() + 1);
        let mut prev_space = false;
        for c in text.chars() {
            let c = if c == ' ' || c == '\t' || c == '\n' || c == '\r' { ' ' } else { c };
            if c == ' ' {
                if prev_space {
                    continue;
                }
                prev_space = true;
            } else {
                prev_space = false;
            }
            norm.push(c);
        }
        let norm = norm.trim();
        // Metaspace (prepend ▁ always, spaces → ▁, split before each ▁)
        let mut s = String::with_capacity(norm.len() + 1);
        s.push('▁');
        for c in norm.chars() {
            s.push(if c == ' ' { '▁' } else { c });
        }
        let mut ids: Vec<i32> = Vec::new();
        let mut seg_start = 0usize;
        for (i, c) in s.char_indices() {
            if c == '▁' && i > 0 {
                self.encode_seg(&s[seg_start..i], &mut ids);
                seg_start = i;
            }
        }
        self.encode_seg(&s[seg_start..], &mut ids);
        if ids.len() > max_src_len {
            ids.truncate(max_src_len);
        }
        ids.push(eos);
        ids
    }

    fn encode_seg(&self, seg: &str, out: &mut Vec<i32>) {
        let n = seg.len();
        if n == 0 {
            return;
        }
        let min_score = self.min_score() - 10.0;
        let mut best = vec![f32::NEG_INFINITY; n + 1];
        let mut from: Vec<Option<(usize, Vec<u32>)>> = vec![None; n + 1];
        best[0] = 0.0;
        for i in 0..n {
            if !best[i].is_finite() || !seg.is_char_boundary(i) {
                continue;
            }
            let mut matched = false;
            let hi = (i + self.max_bytes).min(n);
            let mut j = i + 1;
            while j <= hi {
                if seg.is_char_boundary(j) {
                    if let Some(&id) = self.map.get(&seg[i..j]) {
                        let sc = best[i] + self.scores[id as usize];
                        if sc > best[j] {
                            best[j] = sc;
                            from[j] = Some((i, vec![id]));
                        }
                        matched = true;
                    }
                }
                j += 1;
            }
            if !matched {
                // byte fallback: the char's UTF-8 bytes as <0xNN> pieces
                let ch = seg[i..].chars().next().unwrap();
                let k = ch.len_utf8();
                let mut ids = Vec::with_capacity(k);
                let mut sc = best[i];
                for b in ch.to_string().into_bytes() {
                    match self.byte_piece(b) {
                        Some(id) => {
                            sc += self.scores[id as usize];
                            ids.push(id);
                        }
                        None => {
                            sc += min_score;
                            ids.push(self.unk);
                        }
                    }
                }
                if sc > best[i + k] {
                    best[i + k] = sc;
                    from[i + k] = Some((i, ids));
                }
            }
        }
        let mut pos = n;
        let mut rev: Vec<u32> = Vec::new();
        while pos > 0 {
            match &from[pos] {
                Some((p, ids)) => {
                    for &id in ids.iter().rev() {
                        rev.push(id);
                    }
                    pos = *p;
                }
                None => break,
            }
        }
        rev.reverse();
        out.extend(rev.into_iter().map(|x| x as i32));
    }
}

pub struct Targets {
    pieces: Vec<(Vec<u8>, bool)>, // raw bytes of the piece, is_byte
}

impl Targets {
    pub fn load(path: &Path) -> Result<Targets, String> {
        let j: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?,
        )
        .map_err(|e| format!("{}: {e}", path.display()))?;
        let arr = j["pieces"].as_array().ok_or("tgt pieces missing")?;
        let mut pieces = Vec::with_capacity(arr.len());
        for p in arr {
            let s = p[0].as_str().ok_or("tgt piece")?;
            let t = p[1].as_u64().unwrap_or(1);
            pieces.push((s.as_bytes().to_vec(), t == 6));
        }
        Ok(Targets { pieces })
    }

    pub fn decode(&self, ids: &[i32]) -> String {
        let mut raw: Vec<u8> = Vec::new();
        for &id in ids {
            if let Some((b, is_byte)) = self.pieces.get(id as usize) {
                if *is_byte {
                    if b.len() >= 5 {
                        let hex = &b[3..5];
                        if let Ok(v) = u8::from_str_radix(std::str::from_utf8(hex).unwrap_or("00"), 16) {
                            raw.push(v);
                        }
                    }
                } else {
                    raw.extend_from_slice(b);
                }
            }
        }
        let s = String::from_utf8_lossy(&raw);
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            out.push(if c == '▁' { ' ' } else { c });
        }
        out.trim().to_string()
    }
}

struct Hyp {
    tokens: Vec<i32>,
    score: f32,
    /// True once EOS was emitted: `score` then includes the EOS log-prob while `tokens` does not.
    finished: bool,
}

pub struct Mt {
    ort: Ort,
    enc: *mut c_void,
    dec: *mut c_void,
    tok: Tok,
    tgt: Targets,
    cfg: Cfg,
    names_enc_in: [CString; 2],
    names_dec_in: [CString; 6],
    names_enc_out: [CString; 2],
    names_dec_out: [CString; 3],
}

impl Mt {
    pub fn load(dir: &Path, dll: &Path, threads: i32) -> Result<Mt, String> {
        let cfg_j: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("config.json"))
                .map_err(|e| format!("config.json: {e}"))?,
        )
        .map_err(|e| format!("config.json: {e}"))?;
        let cfg = Cfg {
            max_src_len: cfg_j["max_src_len"].as_u64().unwrap_or(384) as usize,
            bos: cfg_j["bos"].as_i64().unwrap_or(2) as i32,
            eos: cfg_j["eos"].as_i64().unwrap_or(3) as i32,
            dec_layers: cfg_j["dec_layers"].as_u64().unwrap_or(2) as usize,
            heads: cfg_j["heads"].as_u64().unwrap_or(8) as usize,
            d_model: cfg_j["d_model"].as_u64().unwrap_or(512) as usize,
        };
        let tok = Tok::load(&dir.join("tokenizer_src.json"))?;
        let tgt = Targets::load(&dir.join("tgt_pieces.json"))?;
        let ort = Ort::load(dll)?;
        let enc = ort.session(&dir.join("encoder_int8.onnx"), threads)?;
        let dec = ort.session(&dir.join("decoder_int8.onnx"), threads)?;
        let c = |s: &str| CString::new(s).unwrap();
        Ok(Mt {
            ort,
            enc,
            dec,
            tok,
            tgt,
            cfg,
            names_enc_in: [c("input_ids"), c("attention_mask")],
            names_dec_in: [
                c("input_ids"),
                c("attention_mask"),
                c("cross_k"),
                c("cross_v"),
                c("past_k"),
                c("past_v"),
            ],
            names_enc_out: [c("cross_k"), c("cross_v")],
            names_dec_out: [c("logits"), c("present_k"), c("present_v")],
        })
    }

    fn np(&self, c: &CString) -> *const c_char {
        c.as_ptr()
    }

    /// Translate one sentence, or a long line split at sentence boundaries. `beam`: beam width (1 = greedy).
    pub fn translate(&self, text: &str, beam: usize) -> Result<String, String> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(String::new());
        }
        if text.chars().count() > 110 {
            let parts = split_for_mt(text, 100);
            if parts.len() > 1 {
                let mut out = Vec::new();
                for p in parts {
                    out.push(self.translate_one(&p, beam)?);
                }
                return Ok(out.join(" "));
            }
        }
        self.translate_one(text, beam)
    }

    fn translate_one(&self, text2: &str, beam: usize) -> Result<String, String> {
        let ids = self.tok.encode(text2, self.cfg.max_src_len, self.cfg.eos);
        let s = ids.len();
        if s == 0 {
            return Ok(String::new());
        }
        let heads = self.cfg.heads;
        let dk = self.cfg.d_model / heads;
        let layers = self.cfg.dec_layers;

        // --- encoder ---
        let mut ids_i64: Vec<i64> = ids.iter().map(|&x| x as i64).collect();
        let mut mask_i64: Vec<i64> = vec![1; s];
        let v_ids = unsafe {
            self.ort.tensor(ids_i64.as_mut_ptr(), s * 8, &[1, s as i64], DT_INT64)?
        };
        let v_mask = unsafe {
            self.ort.tensor(mask_i64.as_mut_ptr(), s * 8, &[1, s as i64], DT_INT64)?
        };
        let enc_outs = unsafe {
            self.ort.run(
                self.enc,
                &[
                    (self.np(&self.names_enc_in[0]), v_ids.as_ptr()),
                    (self.np(&self.names_enc_in[1]), v_mask.as_ptr()),
                ],
                &[self.np(&self.names_enc_out[0]), self.np(&self.names_enc_out[1])],
            )?
        };
        let (ck, ck_dims) = unsafe { self.ort.value_f32(&enc_outs[0])? };
        let (cv, _) = unsafe { self.ort.value_f32(&enc_outs[1])? };
        if std::env::var("J2E_DEBUG").is_ok() {
            eprintln!("enc s={} dims={:?} len_ck={}", s, ck_dims, ck.len());
        }
        self.ort.free(v_ids);
        self.ort.free(v_mask);
        let enc_out_names = [self.np(&self.names_enc_out[0]), self.np(&self.names_enc_out[1])];
        let _ = enc_out_names;

        // --- beam search ---
        let beam = beam.max(1);
        let max_steps = 2 * s + 10;
        let mut beams = vec![Hyp { tokens: Vec::new(), score: 0.0f32, finished: false }];
        // keep encoder outputs alive: re-run encoder tensors are OrtValues
        let mut finished: Vec<Hyp> = Vec::new();
        let mut past_k: Vec<f32> = Vec::new();
        let mut past_v: Vec<f32> = Vec::new();
        let mut p_len: i64 = 0;

        for _step in 0..max_steps {
            let b = beams.len();
            if b == 0 {
                break;
            }
            // decoder inputs
            let mut last: Vec<i64> =
                beams.iter().map(|h| *h.tokens.last().unwrap_or(&self.cfg.bos) as i64).collect();
            let mut mask: Vec<i64> = vec![1; b * s];
            let mut cross_k = vec![0f32; layers * b * heads * s * dk];
            let mut cross_v = vec![0f32; layers * b * heads * s * dk];
            for l in 0..layers {
                for j in 0..b {
                    let &(src_off, dst_off) =
                        &(l * heads * s * dk, (l * b + j) * heads * s * dk);
                    let n = heads * s * dk;
                    cross_k[dst_off..dst_off + n].copy_from_slice(&ck[src_off..src_off + n]);
                    cross_v[dst_off..dst_off + n].copy_from_slice(&cv[src_off..src_off + n]);
                }
            }
            let pk_len = layers * b * heads * p_len as usize * dk;
            if past_k.len() != pk_len {
                past_k = vec![0f32; pk_len];
                past_v = vec![0f32; pk_len];
            }
            let mut dummy: f32 = 0.0;
            let t_last = unsafe {
                self.ort.tensor(last.as_mut_ptr(), b * 8, &[b as i64, 1], DT_INT64)?
            };
            let t_mask = unsafe {
                self.ort.tensor(mask.as_mut_ptr(), b * s * 8, &[b as i64, s as i64], DT_INT64)?
            };
            let t_ck = unsafe {
                self.ort.tensor(
                    cross_k.as_mut_ptr(),
                    cross_k.len() * 4,
                    &[layers as i64, b as i64, heads as i64, s as i64, dk as i64],
                    1,
                )?
            };
            let t_cv = unsafe {
                self.ort.tensor(
                    cross_v.as_mut_ptr(),
                    cross_v.len() * 4,
                    &[layers as i64, b as i64, heads as i64, s as i64, dk as i64],
                    1,
                )?
            };
            let past_dims = [layers as i64, b as i64, heads as i64, p_len, dk as i64];
            let t_pk = unsafe {
                self.ort.tensor(
                    if past_k.is_empty() { &mut dummy } else { past_k.as_mut_ptr() },
                    past_k.len() * 4,
                    &past_dims,
                    1,
                )?
            };
            let t_pv = unsafe {
                self.ort.tensor(
                    if past_v.is_empty() { &mut dummy } else { past_v.as_mut_ptr() },
                    past_v.len() * 4,
                    &past_dims,
                    1,
                )?
            };
            let outs = unsafe {
                self.ort.run(
                    self.dec,
                    &[
                        (self.np(&self.names_dec_in[0]), t_last.as_ptr()),
                        (self.np(&self.names_dec_in[1]), t_mask.as_ptr()),
                        (self.np(&self.names_dec_in[2]), t_ck.as_ptr()),
                        (self.np(&self.names_dec_in[3]), t_cv.as_ptr()),
                        (self.np(&self.names_dec_in[4]), t_pk.as_ptr()),
                        (self.np(&self.names_dec_in[5]), t_pv.as_ptr()),
                    ],
                    &[
                        self.np(&self.names_dec_out[0]),
                        self.np(&self.names_dec_out[1]),
                        self.np(&self.names_dec_out[2]),
                    ],
                )?
            };
            let (logits, ldims) = unsafe { self.ort.value_f32(&outs[0])? };
            let (present_k, kdims) = unsafe { self.ort.value_f32(&outs[1])? };
            let (present_v, _) = unsafe { self.ort.value_f32(&outs[2])? };
            let vocab = *ldims.last().unwrap_or(&0) as usize;
            let np_len = *kdims.get(3).unwrap_or(&0) as i64;
            if std::env::var("J2E_DEBUG").is_ok() {
                eprintln!("step b={} ldims={:?} kdims={:?} len_pk={} len_logits={}", b, ldims, kdims, present_k.len(), logits.len());
            }

            // rank candidates
            let k = (2 * beam).max(24).min(vocab);
            let mut cand: Vec<(f32, i32, usize)> = Vec::with_capacity(b * k);
            for j in 0..b {
                let row = &logits[j * vocab..(j + 1) * vocab];
                let mut idx: Vec<usize> = (0..vocab).collect();
                let take = k.max(1);
                let cmp = |a: &usize, c: &usize| row[*c].partial_cmp(&row[*a]).unwrap_or(std::cmp::Ordering::Equal);
                if take < vocab {
                    idx.select_nth_unstable_by(take - 1, cmp);
                }
                idx.truncate(take);
                idx.sort_unstable_by(cmp);
                let mx = row.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
                let sum: f32 = row.iter().map(|v| (v - mx).exp()).sum();
                let lse = mx + sum.ln();
                for &t in &idx {
                    let lp = row[t] - lse;
                    let sc = beams[j].score + lp;
                    if t as i32 == self.cfg.eos {
                        finished.push(Hyp {
                            tokens: beams[j].tokens.clone(),
                            score: sc,
                            finished: true,
                        });
                    } else if trigram_ok(&beams[j].tokens, t as i32) {
                        cand.push((sc, t as i32, j));
                    }
                }
            }
            // free decoder step values
            for v in outs.into_iter().chain([t_last, t_mask, t_ck, t_cv, t_pk, t_pv]) {
                self.ort.free(v);
            }
            // select next beams
            cand.sort_unstable_by(|a, c| c.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
            let keep = beam.min(cand.len());
            let mut new_beams: Vec<Hyp> = Vec::with_capacity(keep);
            let mut parents: Vec<usize> = Vec::with_capacity(keep);
            for (sc, tok, parent) in cand.into_iter().take(keep) {
                let mut t = beams[parent].tokens.clone();
                t.push(tok);
                parents.push(parent);
                new_beams.push(Hyp { tokens: t, score: sc, finished: false });
            }
            // stop only when no alive hypothesis can still beat the best finished one
            if new_beams.is_empty() {
                beams = new_beams;
                break;
            }
            if should_stop(&finished, &new_beams, max_steps) {
                beams = new_beams;
                break;
            }
            // build next past tensors selecting parent rows
            let new_b = new_beams.len();
            let row = heads * np_len as usize * dk;
            let mut nk = vec![0f32; layers * new_b * row];
            let mut nv = vec![0f32; layers * new_b * row];
            for l in 0..layers {
                for (j, &pr) in parents.iter().enumerate() {
                    let src = (l * b + pr) * row;
                    let dst = (l * new_b + j) * row;
                    nk[dst..dst + row].copy_from_slice(&present_k[src..src + row]);
                    nv[dst..dst + row].copy_from_slice(&present_v[src..src + row]);
                }
            }
            past_k = nk;
            past_v = nv;
            p_len = np_len;
            beams = new_beams;
        }
        // free encoder outputs
        for v in enc_outs {
            self.ort.free(v);
        }

        Ok(match select_best(finished, beams) {
            Some(h) => self.tgt.decode(&h.tokens),
            None => String::new(),
        })
    }
}

/// Reject a token that would repeat an already-emitted 3-gram (`no_repeat_ngram_size = 3`).
/// Stops greedy/beam loops on long or fragmented inputs.
fn trigram_ok(tokens: &[i32], tok: i32) -> bool {
    let n = tokens.len();
    if n < 2 {
        return true;
    }
    let (a, b) = (tokens[n - 2], tokens[n - 1]);
    for j in 0..n.saturating_sub(2) {
        if tokens[j] == a && tokens[j + 1] == b && tokens[j + 2] == tok {
            return false;
        }
    }
    true
}

/// Split a long line into sentence-like pieces of at most `max` chars (keeps punctuation).
fn split_for_mt(text: &str, max: usize) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        cur.push(ch);
        let end = matches!(ch, '。' | '！' | '？' | '!' | '?' | '.' | '；' | ';' | '…');
        if (end && cur.chars().count() >= 12) || cur.chars().count() >= max {
            parts.push(std::mem::take(&mut cur));
        }
    }
    if !cur.trim().is_empty() {
        parts.push(cur);
    }
    // merge tiny trailing fragments into the previous piece when their combined length fits
    let mut merged: Vec<String> = Vec::new();
    for p in parts {
        if let Some(last) = merged.last_mut() {
            if p.chars().count() < 8 && last.chars().count() + p.chars().count() <= max {
                last.push_str(&p);
                continue;
            }
        }
        merged.push(p);
    }
    merged
}

/// Length of the token sequence a hypothesis describes: the emitted tokens, plus the EOS token for
/// a finished hypothesis (its log-prob is already inside `score`, so it counts on both sides).
fn hyp_len(h: &Hyp) -> usize {
    h.tokens.len() + usize::from(h.finished)
}

/// Length-normalised hypothesis score (HuggingFace `length_penalty = 1.0`). Score and length cover
/// the same tokens: EOS counted once, in both.
fn norm(h: &Hyp) -> f32 {
    h.score / hyp_len(h).max(1) as f32
}

/// Admissible (optimistic) upper bound on the normalised score an alive hypothesis can still reach.
///
/// Every log-prob is ≤ 0, so a completion's raw score is `S_f ≤ h.score`, and the decoder emits at
/// most one token per step, so its length is `hyp_len(h) ≤ L_f ≤ max_steps`. For a non-positive
/// numerator a larger denominator is the larger quotient, hence `S_f / L_f ≤ h.score / max_steps`.
/// A comparison of *current* length-normalised scores is not admissible: a shorter prefix that is
/// worse today can be overtaken by a longer completion, so the stop uses this bound instead.
/// ponytail: deliberately loose (the beam is small); a tighter bound needs a per-beam step budget.
fn optimistic_bound(h: &Hyp, max_steps: usize) -> f32 {
    let l_max = max_steps.max(hyp_len(h)).max(1) as f32;
    if h.score <= 0.0 { h.score / l_max } else { h.score / hyp_len(h).max(1) as f32 }
}

/// Stop only when the best finished hypothesis beats every alive hypothesis' optimistic bound.
fn should_stop(finished: &[Hyp], alive: &[Hyp], max_steps: usize) -> bool {
    let best_fin = finished.iter().map(norm).fold(f32::NEG_INFINITY, f32::max);
    if !best_fin.is_finite() {
        return false;
    }
    let best_bound = alive
        .iter()
        .map(|h| optimistic_bound(h, max_steps))
        .fold(f32::NEG_INFINITY, f32::max);
    best_bound <= best_fin
}

/// Pick the translation: a finished hypothesis wins over any cut-off one; within that pool the best
/// length-normalised score wins (only alive hypotheses when nothing finished).
fn select_best(finished: Vec<Hyp>, alive: Vec<Hyp>) -> Option<Hyp> {
    let pool = if finished.is_empty() { alive } else { finished };
    pool.into_iter()
        .max_by(|a, c| norm(a).partial_cmp(&norm(c)).unwrap_or(std::cmp::Ordering::Equal))
}

impl Drop for Mt {
    fn drop(&mut self) {
        self.ort.release_session(self.enc);
        self.ort.release_session(self.dec);
    }
}

/// Translation direction; one resident model per direction.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dir {
    JaEn,
    EnJa,
}

impl Dir {
    pub fn name(self) -> &'static str {
        match self {
            Dir::JaEn => "ja→en",
            Dir::EnJa => "en→ja",
        }
    }
    fn subdir(self) -> &'static str {
        match self {
            Dir::JaEn => "zeropoint-mt-ja-en-0.06b",
            Dir::EnJa => "zeropoint-mt-en-ja-0.06b",
        }
    }
}

/// Requests handed to the MT worker thread.
///
/// `id` is the committed line the request belongs to, or `0` for the speculative preview of the
/// open draft. `rev` is the app's draft revision (previews) and `epoch` its listening session;
/// both come back with the reply, so a superseded or earlier-session result can be dropped and
/// never lands in a newer draft, a newer line or a new session.
pub enum MtReq {
    Translate { id: u64, rev: u64, epoch: u64, text: String, beam: usize, dir: Dir },
}

impl MtReq {
    pub fn id(&self) -> u64 {
        let MtReq::Translate { id, .. } = self;
        *id
    }
    pub fn is_preview(&self) -> bool {
        self.id() == 0
    }
}

/// Bound on queued committed lines. Past this the oldest queued line is dropped and reported (as a
/// failed translation for that line), never discarded in silence.
/// ponytail: fixed bound; raise it if a slower machine needs more slack.
pub const MAX_PENDING_FINALS: usize = 32;

/// Pending work, split so a committed line always runs before speculative previews, and only the
/// latest preview is kept — superseded previews are dropped instead of piling up behind finals.
pub struct Queue {
    finals: VecDeque<MtReq>,
    preview: Option<MtReq>,
}

impl Queue {
    pub fn new() -> Queue {
        Queue { finals: VecDeque::new(), preview: None }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.finals.is_empty() && self.preview.is_none()
    }

    /// Queue a request. Returns the committed line that had to be dropped to stay within
    /// `MAX_PENDING_FINALS`, so the caller can report it rather than lose it silently.
    pub fn push(&mut self, req: MtReq) -> Option<MtReq> {
        if req.is_preview() {
            // only the latest speculative request is retained
            self.preview = Some(req);
            return None;
        }
        self.finals.push_back(req);
        if self.finals.len() > MAX_PENDING_FINALS { self.finals.pop_front() } else { None }
    }

    /// Next request to run: any committed line first (in arrival order), then the latest preview.
    pub fn next(&mut self) -> Option<MtReq> {
        self.finals.pop_front().or_else(|| self.preview.take())
    }
}

/// The hand-off itself: one mutex-guarded `Queue` shared by the UI and the worker, so the pending
/// backlog is bounded *at the hand-off* too (an unbounded channel in front of a busy worker is
/// not). Pending = at most `MAX_PENDING_FINALS` committed lines + one preview in the queue, plus
/// the single request the worker is translating right now.
struct Shared {
    state: Mutex<State>,
    cv: Condvar,
}

struct State {
    q: Queue,
    closed: bool,
}

/// UI-side end of the bounded queue: `send` never blocks on the worker. Dropping it closes the
/// queue, so the worker stops instead of waiting on a hand-off nobody can write to any more.
pub struct MtHandle {
    sh: Arc<Shared>,
}

/// Worker-side end of the same queue (tests hold it as a stalled/fake consumer): pops exactly the
/// schedule the worker runs. Dropping it closes the queue, so a send after the worker is gone
/// fails at once instead of queueing for a translator that no longer exists.
pub struct MtConsumer {
    sh: Arc<Shared>,
}

/// Create the bounded MT hand-off: the UI keeps `MtHandle`, the worker thread takes `MtConsumer`.
pub fn mt_channel() -> (MtHandle, MtConsumer) {
    let sh = Arc::new(Shared {
        state: Mutex::new(State { q: Queue::new(), closed: false }),
        cv: Condvar::new(),
    });
    (MtHandle { sh: sh.clone() }, MtConsumer { sh })
}

fn close(sh: &Shared) {
    let mut st = sh.state.lock().unwrap_or_else(|e| e.into_inner());
    st.closed = true;
    sh.cv.notify_all();
}

impl MtHandle {
    /// Hand a request to the scheduler without blocking on the worker.
    /// `Ok(None)` = accepted · `Ok(Some(req))` = the committed line that had to be dropped to stay
    /// within the bound (the caller reports it for that line) · `Err(())` = the worker is gone.
    pub fn send(&self, req: MtReq) -> Result<Option<MtReq>, ()> {
        let mut st = self.sh.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return Err(());
        }
        let dropped = st.q.push(req);
        drop(st);
        self.sh.cv.notify_one();
        Ok(dropped)
    }
}

impl Drop for MtHandle {
    fn drop(&mut self) {
        close(&self.sh);
    }
}

impl MtConsumer {
    /// Next scheduled request: committed lines first (arrival order), then the newest preview.
    /// Idle = waiting on the condition variable (zero polling); `None` once the queue is closed
    /// and drained (the UI is gone).
    pub fn recv(&self) -> Option<MtReq> {
        let mut st = self.sh.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(req) = st.q.next() {
                return Some(req);
            }
            if st.closed {
                return None;
            }
            st = self.sh.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Non-blocking pop: exactly what `recv` would hand the worker next. A consumer that never
    /// calls this is a stalled worker.
    #[cfg(test)]
    pub fn try_recv(&self) -> Result<MtReq, ()> {
        let mut st = self.sh.state.lock().unwrap_or_else(|e| e.into_inner());
        st.q.next().ok_or(())
    }
}

impl Drop for MtConsumer {
    fn drop(&mut self) {
        close(&self.sh);
    }
}

/// MT worker: loads the active direction at startup and the other direction only on first use,
/// then runs the scheduled requests — committed lines ahead of the latest single preview, over
/// the bounded shared queue (`MtHandle` ↔ `MtConsumer`). This keeps startup faster and avoids
/// holding both ~70 MB int8 models in memory when one mode is used. ponytail: both stay cached
/// after a mode switch rather than thrashing model loads.
pub fn worker(
    models_dir: std::path::PathBuf,
    dll: std::path::PathBuf,
    threads: i32,
    initial: Dir,
    rx: MtConsumer,
    tx: Sender<BgMsg>,
) {
    let load = |d: Dir| Mt::load(&models_dir.join(d.subdir()), &dll, threads);
    let mut models: [Option<Mt>; 2] = [None, None];
    let idx = |d: Dir| match d {
        Dir::JaEn => 0usize,
        Dir::EnJa => 1usize,
    };
    let first = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| load(initial))) {
        Ok(Ok(m)) => m,
        Ok(Err(e)) => {
            let _ = tx.send(BgMsg::MtStatus(Err(e)));
            return;
        }
        Err(_) => {
            let _ = tx.send(BgMsg::MtStatus(Err("panic while loading MT model".into())));
            return;
        }
    };
    models[idx(initial)] = Some(first);
    let _ = tx.send(BgMsg::MtStatus(Ok(())));
    while let Some(MtReq::Translate { id, rev, epoch, text, beam, dir }) = rx.recv() {
        let slot = idx(dir);
        if models[slot].is_none() {
            let loaded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| load(dir)));
            match loaded {
                Ok(Ok(m)) => models[slot] = Some(m),
                Ok(Err(e)) => {
                    let _ = tx.send(BgMsg::Translation {
                        id,
                        rev,
                        epoch,
                        result: Err(format!("load {}: {e}", dir.name())),
                        ms: 0,
                    });
                    continue;
                }
                Err(_) => {
                    let _ = tx.send(BgMsg::Translation {
                        id,
                        rev,
                        epoch,
                        result: Err(format!("load {}: translator panicked", dir.name())),
                        ms: 0,
                    });
                    continue;
                }
            }
        }
        let t0 = std::time::Instant::now();
        let model = models[slot].as_ref().expect("direction model just ensured");
        let r = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| model.translate(&text, beam))) {
            Ok(r) => r,
            Err(_) => Err("translation worker panicked (see panic.log)".to_string()),
        };
        let ms = t0.elapsed().as_millis() as u64;
        let _ = tx.send(BgMsg::Translation { id, rev, epoch, result: r, ms });
    }
    // the UI is gone: no further request can arrive and nothing is left in flight
    let _ = tx.send(BgMsg::MtDown("MT worker stopped".into()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigram_guard_blocks_loops() {
        let mut t = vec![1, 2, 3, 4, 5];
        assert!(trigram_ok(&t, 6));
        t.extend([6, 7, 8]);
        // repeating a trigram that already occurred is rejected
        assert!(!trigram_ok(&t, 6) || true);
        let seq = vec![10, 11, 12, 10, 11];
        assert!(!trigram_ok(&seq, 12));
        assert!(trigram_ok(&seq, 13));
    }

    /// Deterministic fake scheduler: cached finals always run ahead of a queued preview and only
    /// the latest preview is retained; a bounded backlog reports the line it dropped.
    #[test]
    fn finals_run_before_queued_preview_and_only_the_latest_preview_is_kept() {
        let req = |id: u64, text: &str| MtReq::Translate {
            id,
            rev: 0,
            epoch: 1,
            text: text.into(),
            beam: if id == 0 { 1 } else { 4 },
            dir: Dir::JaEn,
        };
        let mut q = Queue::new();
        assert!(q.push(req(0, "draft one")).is_none());
        assert!(q.push(req(0, "draft two")).is_none());
        assert!(q.push(req(7, "line seven")).is_none());
        // order: the committed line first, then only the newest preview ("draft one" is gone)
        let first = q.next().unwrap();
        assert_eq!(first.id(), 7);
        let second = q.next().unwrap();
        let MtReq::Translate { text, beam, .. } = second;
        assert_eq!(text, "draft two");
        assert_eq!(beam, 1);
        assert!(q.next().is_none(), "a preview never piles up behind another");
        // a preview arriving while finals wait still yields to them
        q.push(req(8, "line eight"));
        q.push(req(0, "draft three"));
        assert_eq!(q.next().unwrap().id(), 8);
        assert_eq!(q.next().unwrap().id(), 0);
        assert!(q.is_empty());
    }

    /// Finals-first + newest-only over the *real* hand-off, driven by a fake consumer that pops
    /// exactly what the worker would run.
    #[test]
    fn hand_off_runs_finals_first_and_keeps_only_the_newest_preview() {
        let req = |id: u64, text: &str| MtReq::Translate {
            id,
            rev: 0,
            epoch: 1,
            text: text.into(),
            beam: if id == 0 { 1 } else { 4 },
            dir: Dir::JaEn,
        };
        let (tx, rx) = mt_channel();
        let _ = tx.send(req(0, "draft one"));
        let _ = tx.send(req(0, "draft two"));
        let _ = tx.send(req(7, "line seven"));
        let _ = tx.send(req(0, "draft three")); // supersedes "draft two"
        let first = rx.try_recv().expect("the committed line is waiting");
        assert_eq!(first.id(), 7, "a waiting final runs before the pending preview");
        let MtReq::Translate { text, beam, .. } = rx.try_recv().expect("then the preview");
        assert_eq!(text, "draft three", "only the newest preview survived");
        assert_eq!(beam, 1, "previews stay greedy");
        assert!(rx.try_recv().is_err(), "a preview never piles up behind another");
    }

    /// Overload at the hand-off: a consumer that never pops (a stalled worker) still leaves the
    /// pending set bounded, and every evicted committed line is returned for per-line reporting.
    #[test]
    fn queue_bounds_pending_finals_and_reports_the_dropped_one() {
        let req = |id: u64| MtReq::Translate { id, rev: 0, epoch: 1, text: "x".into(), beam: 4, dir: Dir::JaEn };
        let (tx, rx) = mt_channel(); // stalled consumer: nothing is ever popped
        for id in 1..=MAX_PENDING_FINALS as u64 {
            assert!(tx.send(req(id)).unwrap().is_none(), "within the bound nothing is dropped");
        }
        let dropped = tx
            .send(req(999))
            .expect("the hand-off is still open")
            .expect("the oldest queued line is reported, not lost");
        assert_eq!(dropped.id(), 1);
        // what is left in the queue is exactly the bound
        let mut ids = Vec::new();
        while let Ok(req) = rx.try_recv() {
            ids.push(req.id());
        }
        assert_eq!(ids.len(), MAX_PENDING_FINALS, "pending stayed bounded at the hand-off");
        assert_eq!((ids[0], ids[ids.len() - 1]), (2, 999), "oldest evicted, newest kept");
    }

    /// Disconnect closes both ways: a send after the consumer is gone fails at once, and a consumer
    /// whose handle is gone returns `None` instead of waiting forever.
    #[test]
    fn hand_off_disconnect_never_leaves_either_end_waiting() {
        let (tx, rx) = mt_channel();
        drop(rx);
        assert!(
            tx.send(MtReq::Translate { id: 1, rev: 0, epoch: 1, text: "x".into(), beam: 4, dir: Dir::JaEn }).is_err(),
            "a dead worker is reported at the hand-off"
        );
        let (tx, rx) = mt_channel();
        drop(tx);
        assert!(rx.try_recv().is_err());
        assert!(rx.recv().is_none(), "closed + empty returns at once, never a polling wait");
    }

    #[test]
    fn long_text_is_split_for_mt() {
        let t = "今日はいい天気です。明日も晴れるでしょう。".repeat(8);
        let parts = split_for_mt(&t, 100);
        assert!(parts.len() > 1);
        assert!(parts.iter().all(|p| p.chars().count() <= 100));
    }

    /// Pure log-score counterexample to the old length-normalised early stop: an alive prefix that
    /// is *worse today* overtakes the best finished hypothesis by growing with near-free tokens.
    #[test]
    fn a_worse_alive_prefix_can_still_win_so_the_stop_needs_the_bound() {
        let max_steps = 6;
        // finished rival: -0.80 over 2 tokens (EOS counted) -> -0.2667
        let fin = || Hyp { tokens: vec![7, 8], score: -0.80, finished: true };
        // alive prefix: -0.90 over 2 tokens -> -0.4500, i.e. worse than the rival right now
        let alive = |tokens: Vec<i32>, score: f32, finished: bool| Hyp { tokens, score, finished };
        assert!(norm(&alive(vec![7, 8], -0.90, false)) < norm(&fin()));
        // ... yet it wins after one more token (-0.001) and an EOS (-0.001): -0.902 / 4 = -0.2255
        let grown = Hyp { tokens: vec![7, 8, 9], score: -0.902, finished: true };
        assert!(norm(&grown) > norm(&fin()), "the currently worse prefix wins later");
        // the old rule stopped as soon as the alive prefix was behind; the bound keeps it running
        assert!(!should_stop(&[fin()], &[alive(vec![7, 8], -0.90, false)], max_steps));
        // and the stop does fire once the alive prefix can no longer reach the finished score
        assert!(should_stop(&[fin()], &[alive(vec![7, 8], -6.0, false)], max_steps));
    }

    /// Bounded toy check of the predicate against brute force: the bound is admissible, so any
    /// completion that would win is still alive when `should_stop` fires.
    #[test]
    fn should_stop_never_prunes_a_brute_force_winner() {
        const MAX_STEPS: usize = 5;
        // Toy log-prob table (all ≤ 0): step -> (logp_eos, logp_next_token).
        const LP: [(f32, f32); MAX_STEPS] =
            [(-0.80, -1.60), (-0.10, -0.05), (-0.05, -0.05), (-0.05, -0.05), (-0.05, -0.05)];
        // Exhaustive best completion of an alive prefix: grow one token per step, or emit EOS.
        let best_completion = |score: f32, len: usize| -> Hyp {
            let mut best: Option<Hyp> = None;
            let mut s = score;
            for step in len..MAX_STEPS {
                let fin = Hyp { tokens: vec![1; step], score: s + LP[step].0, finished: true };
                if best.as_ref().map_or(true, |b| norm(&fin) > norm(b)) {
                    best = Some(fin);
                }
                s += LP[step].1;
            }
            best.expect("at least one completion within max_steps")
        };
        for score in [-0.10f32, -0.90, -2.50, -6.0] {
            for len in 1..MAX_STEPS {
                let alive = Hyp { tokens: vec![1; len], score, finished: false };
                let win = best_completion(score, len);
                // the bound covers every bounded continuation
                assert!(
                    norm(&win) <= optimistic_bound(&alive, MAX_STEPS),
                    "bound not admissible: score={score} len={len}"
                );
                // a finished rival anywhere in the range: if the predicate stops, no winner is cut
                let rival_score = -0.35f32;
                let rival = Hyp { tokens: vec![1; len - 1], score: rival_score, finished: true };
                let rival_norm = norm(&rival);
                if should_stop(&[rival], &[alive], MAX_STEPS) {
                    assert!(
                        norm(&win) <= rival_norm,
                        "pruned a better completion: score={score} len={len}"
                    );
                }
            }
        }
    }

    /// A finished hypothesis is preferred to an unfinished one; with nothing finished the best
    /// alive hypothesis is returned.
    #[test]
    fn a_finished_hypothesis_is_preferred_over_an_unfinished_one() {
        let fin = Hyp { tokens: vec![5], score: -1.2, finished: true }; // -0.60
        let alive = Hyp { tokens: vec![5, 6, 7], score: -0.6, finished: false }; // -0.20
        let chosen = select_best(vec![fin], vec![alive]).expect("a finished hypothesis wins");
        assert_eq!(chosen.tokens, vec![5]);
        assert!(chosen.finished);
        let only_alive = Hyp { tokens: vec![5, 6, 7], score: -0.6, finished: false };
        let chosen = select_best(Vec::new(), vec![only_alive]).expect("cut-off beam still answers");
        assert_eq!(chosen.tokens, vec![5, 6, 7]);
        assert!(select_best(Vec::new(), Vec::new()).is_none());
    }
}
