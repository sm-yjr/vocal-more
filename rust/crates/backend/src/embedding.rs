// SPDX-License-Identifier: GPL-3.0-only
//! Model-driven semantic embedding index (DashScope `text-embedding-v4` async cache
//! + macOS `NLEmbedding` offline local fallback) for zero-hot-path-latency retrieval.

use crate::persistence;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

pub const EMBEDDING_MODEL: &str = "text-embedding-v4";
pub const EMBEDDING_DIMS: usize = 256;
pub const DASHSCOPE_SPACE: &str = "dashscope:text-embedding-v4:256";
pub const APPLE_ZH_SPACE: &str = "apple:nl-sentence:zh-Hans";
pub const APPLE_EN_SPACE: &str = "apple:nl-sentence:en";
pub const MAX_DASHSCOPE_EMBED_BATCH: usize = 10;
const EMBEDDING_CACHE_SCHEMA_VERSION: u32 = 1;
const MAX_CACHE_ENTRIES_PER_SPACE: usize = 1024;
const MAX_EMBED_INPUT_CHARS: usize = 512;
const MAX_CACHE_BYTES: u64 = 4 * 1024 * 1024;

pub fn cache_path(data_dir: &Path) -> PathBuf {
    data_dir.join("embedding-cache.json")
}

pub fn normalize_embed_text(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_EMBED_INPUT_CHARS)
        .collect()
}

pub fn text_hash(normalized: &str) -> String {
    let digest = Sha256::digest(normalized.as_bytes());
    let mut out = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn normalize_unit_vector(raw: &[f32]) -> Option<Vec<f32>> {
    if raw.is_empty() || raw.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let norm_sq: f64 = raw.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
    if norm_sq <= 1e-12 {
        return None;
    }
    let inv = (1.0 / norm_sq.sqrt()) as f32;
    Some(raw.iter().map(|&v| v * inv).collect())
}

pub fn cosine_similarity(a: &[f32], b: &[f32]) -> Option<f32> {
    if a.is_empty() || a.len() != b.len() {
        return None;
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(&x, &y)| x * y).sum();
    Some(dot.clamp(-1.0, 1.0))
}

/// Monotonic `[0.0, 1.0]` similarity derived from chord distance `sqrt(2*(1-cos))`,
/// preserving separation inside anisotropic sentence embedding spaces.
pub fn angular_similarity(cos: f32) -> f32 {
    let chord = (2.0 * (1.0 - cos.clamp(-1.0, 1.0))).max(0.0).sqrt();
    (1.0 - chord * 0.5).clamp(0.0, 1.0)
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct CachedVector {
    vector: Vec<f32>,
    last_used_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct PersistedEmbeddingCache {
    schema_version: u32,
    spaces: BTreeMap<String, BTreeMap<String, CachedVector>>,
}

#[derive(Clone, Debug, Default)]
pub struct EmbeddingIndex {
    spaces: BTreeMap<String, BTreeMap<String, CachedVector>>,
    dirty: bool,
}

impl EmbeddingIndex {
    pub fn load(path: &Path) -> Self {
        let Ok(meta) = fs::metadata(path) else {
            return Self::default();
        };
        if meta.len() > MAX_CACHE_BYTES {
            return Self::default();
        }
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(parsed) = serde_json::from_str::<PersistedEmbeddingCache>(&raw) else {
            return Self::default();
        };
        if parsed.schema_version != EMBEDDING_CACHE_SCHEMA_VERSION {
            return Self::default();
        }
        let mut index = Self {
            spaces: parsed.spaces,
            dirty: false,
        };
        index.prune_all();
        index
    }

    pub fn save_if_dirty(&mut self, path: &Path) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        self.prune_all();
        let doc = PersistedEmbeddingCache {
            schema_version: EMBEDDING_CACHE_SCHEMA_VERSION,
            spaces: self.spaces.clone(),
        };
        let bytes = serde_json::to_vec(&doc).context("failed to encode embedding cache")?;
        if (bytes.len() as u64) <= MAX_CACHE_BYTES {
            persistence::atomic_write_limited(path, &bytes, MAX_CACHE_BYTES)?;
        }
        self.dirty = false;
        Ok(())
    }

    pub fn clear(&mut self) {
        if !self.spaces.is_empty() {
            self.spaces.clear();
            self.dirty = true;
        }
    }

    pub fn get(&self, space: &str, raw_text: &str) -> Option<&[f32]> {
        let normalized = normalize_embed_text(raw_text);
        if normalized.is_empty() {
            return None;
        }
        let hash = text_hash(&normalized);
        self.spaces
            .get(space)
            .and_then(|map| map.get(&hash))
            .map(|entry| entry.vector.as_slice())
    }

    pub fn insert(&mut self, space: &str, raw_text: &str, vector: &[f32], now: u64) -> bool {
        let normalized = normalize_embed_text(raw_text);
        if normalized.is_empty() {
            return false;
        }
        let Some(unit) = normalize_unit_vector(vector) else {
            return false;
        };
        let hash = text_hash(&normalized);
        let map = self.spaces.entry(space.to_owned()).or_default();
        map.insert(
            hash,
            CachedVector {
                vector: unit,
                last_used_at: now,
            },
        );
        self.dirty = true;
        if map.len() > MAX_CACHE_ENTRIES_PER_SPACE {
            prune_space(map, MAX_CACHE_ENTRIES_PER_SPACE);
        }
        true
    }

    /// Return unique non-empty normalized texts missing from `space`, up to `limit`.
    pub fn missing_texts(&self, space: &str, texts: &[String], limit: usize) -> Vec<String> {
        let map = self.spaces.get(space);
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for raw in texts {
            if out.len() >= limit {
                break;
            }
            let normalized = normalize_embed_text(raw);
            if normalized.is_empty() {
                continue;
            }
            let hash = text_hash(&normalized);
            if !seen.insert(hash.clone()) {
                continue;
            }
            if map.is_some_and(|m| m.contains_key(&hash)) {
                continue;
            }
            out.push(normalized);
        }
        out
    }

    /// Read-only, zero-latency semantic scoring against cached vectors ONLY.
    /// Never performs network I/O or lazy CoreML/NLEmbedding model loading on
    /// the open-mic hot path.
    ///
    /// Prefers unified DashScope `text-embedding-v4` vectors; falls back to
    /// precomputed local macOS `NLEmbedding` vectors when offline.
    pub fn score_candidates_cached(&self, query: &str, candidates: &[String]) -> Vec<Option<f32>> {
        let norm_query = normalize_embed_text(query);
        if norm_query.is_empty() || candidates.is_empty() {
            return vec![None; candidates.len()];
        }

        for space in [DASHSCOPE_SPACE, APPLE_ZH_SPACE, APPLE_EN_SPACE] {
            if let Some(q_vec) = self.get(space, &norm_query) {
                let scores: Vec<Option<f32>> = candidates
                    .iter()
                    .map(|cand| {
                        let c_vec = self.get(space, cand)?;
                        cosine_similarity(q_vec, c_vec).map(angular_similarity)
                    })
                    .collect();
                if scores.iter().any(Option::is_some) {
                    return scores;
                }
            }
        }

        vec![None; candidates.len()]
    }

    /// Background-only local macOS `NLEmbedding` computation for offline fallback.
    /// Must only be invoked off the hot path (e.g. inside `spawn_blocking`).
    pub fn compute_local_batch(texts: &[String]) -> Vec<(String, &'static str, Vec<f32>)> {
        #[cfg(target_os = "macos")]
        {
            let mut out = Vec::new();
            for raw in texts {
                let normalized = normalize_embed_text(raw);
                if normalized.is_empty() {
                    continue;
                }
                let space = local_nl_space_for(&normalized);
                let lang = if space == APPLE_EN_SPACE {
                    "en"
                } else {
                    "zh-Hans"
                };
                if let Some(vec) = macos_nl::sentence_vector(lang, &normalized)
                    && let Some(unit) = normalize_unit_vector(&vec)
                {
                    out.push((normalized, space, unit));
                }
            }
            out
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = texts;
            Vec::new()
        }
    }

    fn prune_all(&mut self) {
        for map in self.spaces.values_mut() {
            prune_space(map, MAX_CACHE_ENTRIES_PER_SPACE);
        }
    }
}

fn prune_space(map: &mut BTreeMap<String, CachedVector>, max_entries: usize) {
    if map.len() <= max_entries {
        return;
    }
    let mut keys: Vec<(String, u64)> = map
        .iter()
        .map(|(k, v)| (k.clone(), v.last_used_at))
        .collect();
    keys.sort_by_key(|(_, ts)| *ts);
    let drop_count = map.len().saturating_sub(max_entries);
    for (k, _) in keys.into_iter().take(drop_count) {
        map.remove(&k);
    }
}

#[cfg(target_os = "macos")]
fn local_nl_space_for(text: &str) -> &'static str {
    let has_cjk = text.chars().any(|ch| {
        matches!(
            ch,
            '\u{3400}'..='\u{4DBF}'
                | '\u{4E00}'..='\u{9FFF}'
                | '\u{F900}'..='\u{FAFF}'
                | '\u{20000}'..='\u{2A6DF}'
        )
    });
    if has_cjk {
        APPLE_ZH_SPACE
    } else {
        APPLE_EN_SPACE
    }
}

/// Parse an OpenAI-compatible `/compatible-mode/v1/embeddings` response body.
pub fn parse_embeddings_response(
    body: &serde_json::Value,
    expected: usize,
) -> Result<Vec<Vec<f32>>> {
    let data = body
        .get("data")
        .and_then(serde_json::Value::as_array)
        .context("embeddings response missing data array")?;
    ensure!(
        !data.is_empty(),
        "embeddings response returned empty data array"
    );
    let mut indexed: Vec<(usize, Vec<f32>)> = Vec::with_capacity(data.len());
    for (fallback_idx, item) in data.iter().enumerate() {
        let idx = item
            .get("index")
            .and_then(serde_json::Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(fallback_idx);
        let raw_vec = item
            .get("embedding")
            .and_then(serde_json::Value::as_array)
            .context("embedding entry missing vector array")?;
        let mut vec = Vec::with_capacity(raw_vec.len());
        for value in raw_vec {
            let num = value
                .as_f64()
                .context("embedding entry contains non-numeric value")?;
            vec.push(num as f32);
        }
        let unit = normalize_unit_vector(&vec).context("embedding vector is zero or non-finite")?;
        indexed.push((idx, unit));
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    ensure!(
        indexed.len() == expected,
        "embeddings response count mismatch: expected {expected}, got {}",
        indexed.len()
    );
    Ok(indexed.into_iter().map(|(_, v)| v).collect())
}

#[cfg(target_os = "macos")]
mod macos_nl {
    use std::{
        ffi::{CString, c_char, c_void},
        sync::{Mutex, OnceLock},
    };

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flag: i32) -> *mut c_void;
    }

    struct SendPtr(*mut c_void);
    unsafe impl Send for SendPtr {}

    fn ensure_loaded() -> bool {
        static LOADED: OnceLock<bool> = OnceLock::new();
        *LOADED.get_or_init(|| unsafe {
            let foundation = dlopen(
                c"/System/Library/Frameworks/Foundation.framework/Foundation".as_ptr(),
                1, // RTLD_LAZY
            );
            let nl = dlopen(
                c"/System/Library/Frameworks/NaturalLanguage.framework/NaturalLanguage".as_ptr(),
                1, // RTLD_LAZY
            );
            !foundation.is_null() && !nl.is_null()
        })
    }

    unsafe fn ns_string(text: &str) -> Option<*mut c_void> {
        let cstr = CString::new(text).ok()?;
        let cls = unsafe { objc_getClass(c"NSString".as_ptr()) };
        if cls.is_null() {
            return None;
        }
        let sel = unsafe { sel_registerName(c"stringWithUTF8String:".as_ptr()) };
        let send: unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_char) -> *mut c_void =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        let obj = unsafe { send(cls, sel, cstr.as_ptr()) };
        (!obj.is_null()).then_some(obj)
    }

    unsafe fn retain_obj(obj: *mut c_void) -> *mut c_void {
        if obj.is_null() {
            return obj;
        }
        let sel = unsafe { sel_registerName(c"retain".as_ptr()) };
        let send: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { send(obj, sel) }
    }

    fn cached_embedding(lang: &str) -> Option<&'static Mutex<SendPtr>> {
        static ZH: OnceLock<Option<Mutex<SendPtr>>> = OnceLock::new();
        static EN: OnceLock<Option<Mutex<SendPtr>>> = OnceLock::new();
        let slot = if lang == "en" { &EN } else { &ZH };
        slot.get_or_init(|| {
            if !ensure_loaded() {
                return None;
            }
            unsafe {
                let pool = objc_autoreleasePoolPush();
                let cls = objc_getClass(c"NLEmbedding".as_ptr());
                let result = if cls.is_null() {
                    None
                } else if let Some(lang_ns) = ns_string(lang) {
                    let sel = sel_registerName(c"sentenceEmbeddingForLanguage:".as_ptr());
                    let send: unsafe extern "C" fn(
                        *mut c_void,
                        *mut c_void,
                        *mut c_void,
                    ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const ());
                    let emb = send(cls, sel, lang_ns);
                    if emb.is_null() {
                        None
                    } else {
                        Some(Mutex::new(SendPtr(retain_obj(emb))))
                    }
                } else {
                    None
                };
                objc_autoreleasePoolPop(pool);
                result
            }
        })
        .as_ref()
    }

    pub fn sentence_vector(lang: &str, text: &str) -> Option<Vec<f32>> {
        let guard = cached_embedding(lang)?.lock().ok()?;
        let emb = guard.0;
        if emb.is_null() {
            return None;
        }
        unsafe {
            let pool = objc_autoreleasePoolPush();
            let result = (|| {
                let text_ns = ns_string(text)?;
                let sel_dim = sel_registerName(c"dimension".as_ptr());
                let send_dim: unsafe extern "C" fn(*mut c_void, *mut c_void) -> usize =
                    std::mem::transmute(objc_msgSend as *const ());
                let dim = send_dim(emb, sel_dim);
                if dim == 0 || dim > 4096 {
                    return None;
                }
                let mut out = vec![0.0_f32; dim];
                let sel_get = sel_registerName(c"getVector:forString:".as_ptr());
                let send_get: unsafe extern "C" fn(
                    *mut c_void,
                    *mut c_void,
                    *mut f32,
                    *mut c_void,
                ) -> bool = std::mem::transmute(objc_msgSend as *const ());
                if !send_get(emb, sel_get, out.as_mut_ptr(), text_ns) {
                    return None;
                }
                Some(out)
            })();
            objc_autoreleasePoolPop(pool);
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dashscope_cache_roundtrip_and_cosine_ranking() {
        let dir = tempfile::tempdir().unwrap();
        let path = cache_path(dir.path());
        let mut idx = EmbeddingIndex::default();
        assert!(idx.insert(DASHSCOPE_SPACE, "audio filter", &[1.0, 0.0, 0.0], 10));
        assert!(idx.insert(
            DASHSCOPE_SPACE,
            "ButterworthHighpass4",
            &[0.95, 0.31, 0.0],
            10
        ));
        assert!(idx.insert(DASHSCOPE_SPACE, "beef noodles", &[0.0, 1.0, 0.0], 10));
        idx.save_if_dirty(&path).unwrap();

        let loaded = EmbeddingIndex::load(&path);
        let scores = loaded.score_candidates_cached(
            "audio filter",
            &["ButterworthHighpass4".into(), "beef noodles".into()],
        );
        assert!(scores[0].unwrap() > scores[1].unwrap());
        assert!(scores[0].unwrap() > 0.8);
    }

    #[test]
    fn parses_openai_compatible_embeddings_response_in_index_order() {
        let payload = json!({
            "data": [
                {"index": 1, "embedding": [0.0, 3.0, 4.0]},
                {"index": 0, "embedding": [3.0, 4.0, 0.0]}
            ]
        });
        let vecs = parse_embeddings_response(&payload, 2).unwrap();
        assert_eq!(vecs.len(), 2);
        assert!((vecs[0][0] - 0.6).abs() < 1e-5);
        assert!((vecs[1][1] - 0.6).abs() < 1e-5);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_nl_embedding_ranks_semantically_related_chinese_higher() {
        let texts = vec![
            "ButterworthHighpass4 滤波器参数调整".into(),
            "低通高通音频滤波和降噪管线".into(),
            "今天中午去楼下吃牛肉拉面".into(),
        ];
        let computed = EmbeddingIndex::compute_local_batch(&texts);
        let mut idx = EmbeddingIndex::default();
        for (text, space, vec) in computed {
            idx.insert(space, &text, &vec, 100);
        }
        let scores = idx.score_candidates_cached(
            "ButterworthHighpass4 滤波器参数调整",
            &[
                "低通高通音频滤波和降噪管线".into(),
                "今天中午去楼下吃牛肉拉面".into(),
            ],
        );
        let rel = scores[0].expect("related zh sentence should produce NLEmbedding score");
        let unrel = scores[1].expect("unrelated zh sentence should produce NLEmbedding score");
        assert!(
            rel > unrel + 0.05,
            "expected related ({rel:.3}) > unrelated ({unrel:.3})"
        );
    }
}
