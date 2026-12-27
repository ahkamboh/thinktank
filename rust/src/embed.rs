//! Local sentence embeddings with no ML runtime.
//!
//! Runs all-MiniLM-L6-v2 (the model the Node version uses, so the 384-dim
//! vectors already stored stay valid) straight from the ONNX file transformers.js
//! downloaded: the weights are read out of `model.onnx`, the BERT encoder is
//! written out here, and matrix products use Apple's Accelerate framework on
//! macOS (a portable loop elsewhere). Tokenization reproduces transformers.js
//! (BertNormalizer, BertPreTokenizer, WordPiece, truncation at 512 tokens),
//! and pooling is mean + L2 normalize, like `pipeline(..., {pooling: 'mean',
//! normalize: true})`.

use crate::js::{is_js_space, WS};
use memmap2::Mmap;
use regex::Regex;
use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

/// Embedding width of all-MiniLM-L6-v2 (must match the vec0 column).
pub const EMBED_DIM: usize = 384;

/// Default model folder: the transformers.js cache the Node version fills.
pub fn default_model_dir(home_dir: &Path) -> PathBuf {
    home_dir.join("models").join("Xenova").join("all-MiniLM-L6-v2")
}

// ---------------------------------------------------------------------------
// Tokenizer (mirrors transformers.js 3.x for a BertTokenizer)
// ---------------------------------------------------------------------------

pub struct Tokenizer {
    vocab: HashMap<String, u32>,
    special: Vec<(String, u32)>,
    unk: u32,
    cls: u32,
    sep: u32,
    max_len: usize,
    max_chars_per_word: usize,
    pre_token: Regex,
    mn: Regex,
    control: Regex,
}

fn is_cjk_bmp(c: char) -> bool {
    // transformers.js tests one UTF-16 unit at a time, so only the BMP ranges
    // of is_chinese_char ever match.
    matches!(c as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF)
}

impl Tokenizer {
    pub fn load(dir: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(dir.join("tokenizer.json"))
            .map_err(|e| format!("cannot read tokenizer.json in {}: {e}", dir.display()))?;
        let v: serde_json::Value =
            serde_json::from_str(&raw).map_err(|e| format!("bad tokenizer.json: {e}"))?;
        let model = &v["model"];
        let vocab_obj = model["vocab"]
            .as_object()
            .ok_or("tokenizer.json has no WordPiece vocab")?;
        let mut vocab = HashMap::with_capacity(vocab_obj.len());
        for (k, id) in vocab_obj {
            if let Some(id) = id.as_u64() {
                vocab.insert(k.clone(), id as u32);
            }
        }
        let mut special = Vec::new();
        if let Some(arr) = v["added_tokens"].as_array() {
            for t in arr {
                if let (Some(c), Some(id)) = (t["content"].as_str(), t["id"].as_u64()) {
                    special.push((c.to_string(), id as u32));
                }
            }
        }
        // Longest first, like the trie's "keep the longest match".
        special.sort_by_key(|(s, _)| std::cmp::Reverse(s.len()));
        let id = |s: &str| vocab.get(s).copied().ok_or(format!("vocab lacks {s}"));
        let unk_tok = model["unk_token"].as_str().unwrap_or("[UNK]");
        let max_chars = model["max_input_chars_per_word"].as_u64().unwrap_or(100) as usize;
        let cfg: serde_json::Value = std::fs::read_to_string(dir.join("tokenizer_config.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(serde_json::Value::Null);
        let max_len = cfg["model_max_length"].as_u64().unwrap_or(512).min(512) as usize;
        let punct = r"\p{P}\x21-\x2F\x3A-\x40\x5B-\x60\x7B-\x7E";
        Ok(Self {
            unk: id(unk_tok)?,
            cls: id("[CLS]")?,
            sep: id("[SEP]")?,
            vocab,
            special,
            max_len,
            max_chars_per_word: max_chars,
            pre_token: Regex::new(&format!("[^{WS}{punct}]+|[{punct}]")).expect("pre-token"),
            mn: Regex::new(r"\p{Mn}").expect("mn"),
            control: Regex::new(r"^[\p{Cc}\p{Cf}\p{Co}]$").expect("control"),
        })
    }

    fn is_control(&self, c: char) -> bool {
        if matches!(c, '\t' | '\n' | '\r') {
            return false;
        }
        let mut b = [0u8; 4];
        self.control.is_match(c.encode_utf8(&mut b))
    }

    /// BertNormalizer: clean text, pad CJK, lowercase, strip accents.
    fn normalize(&self, text: &str) -> String {
        let mut cleaned = String::with_capacity(text.len());
        for c in text.chars() {
            if c == '\0' || c == '\u{FFFD}' || self.is_control(c) {
                continue;
            }
            cleaned.push(if is_js_space(c) { ' ' } else { c });
        }
        let mut padded = String::with_capacity(cleaned.len());
        for c in cleaned.chars() {
            if is_cjk_bmp(c) {
                padded.push(' ');
                padded.push(c);
                padded.push(' ');
            } else {
                padded.push(c);
            }
        }
        let lower = padded.to_lowercase();
        let nfd: String = lower.nfd().collect();
        self.mn.replace_all(&nfd, "").into_owned()
    }

    fn wordpiece(&self, word: &str, out: &mut Vec<u32>) {
        let chars: Vec<char> = word.chars().collect();
        if chars.len() > self.max_chars_per_word {
            out.push(self.unk);
            return;
        }
        let mut pieces = Vec::new();
        let mut start = 0usize;
        while start < chars.len() {
            let mut end = chars.len();
            let mut found = None;
            while start < end {
                let mut sub: String = chars[start..end].iter().collect();
                if start > 0 {
                    sub.insert_str(0, "##");
                }
                if let Some(&id) = self.vocab.get(&sub) {
                    found = Some(id);
                    break;
                }
                end -= 1;
            }
            match found {
                Some(id) => {
                    pieces.push(id);
                    start = end;
                }
                None => {
                    out.push(self.unk);
                    return;
                }
            }
        }
        out.extend(pieces);
    }

    /// Split around added tokens ([CLS], [SEP], ...), longest match first.
    fn split_added<'a>(&self, text: &'a str) -> Vec<(&'a str, Option<u32>)> {
        let mut out = Vec::new();
        let mut start = 0usize;
        let mut i = 0usize;
        let bytes = text.as_bytes();
        while i < text.len() {
            let hit = self
                .special
                .iter()
                .find(|(s, _)| bytes[i..].starts_with(s.as_bytes()));
            if let Some((s, id)) = hit {
                if i > start {
                    out.push((&text[start..i], None));
                }
                out.push((&text[i..i + s.len()], Some(*id)));
                i += s.len();
                start = i;
            } else {
                i += text[i..].chars().next().map_or(1, char::len_utf8);
            }
        }
        if start < text.len() {
            out.push((&text[start..], None));
        }
        out
    }

    /// Token ids for one text: [CLS] tokens [SEP], cut to max_len exactly the
    /// way transformers.js truncates (which drops the trailing [SEP]).
    pub fn encode(&self, text: &str) -> Vec<u32> {
        let mut ids = vec![self.cls];
        for (section, special) in self.split_added(text) {
            if section.is_empty() {
                continue;
            }
            if let Some(id) = special {
                ids.push(id);
                continue;
            }
            let norm = self.normalize(section);
            if norm.is_empty() {
                continue;
            }
            let trimmed = norm.trim_matches(is_js_space);
            for m in self.pre_token.find_iter(trimmed) {
                self.wordpiece(m.as_str(), &mut ids);
            }
        }
        ids.push(self.sep);
        ids.truncate(self.max_len);
        ids
    }
}

// ---------------------------------------------------------------------------
// Reading weights out of model.onnx (a minimal protobuf reader)
// ---------------------------------------------------------------------------

struct Pb<'a> {
    b: &'a [u8],
    i: usize,
}

enum Field<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed,
}

impl<'a> Pb<'a> {
    fn new(b: &'a [u8]) -> Self {
        Self { b, i: 0 }
    }
    fn varint(&mut self) -> Result<u64, String> {
        let mut r = 0u64;
        let mut shift = 0;
        loop {
            let c = *self.b.get(self.i).ok_or("truncated varint")?;
            self.i += 1;
            r |= ((c & 0x7f) as u64) << shift;
            if c < 0x80 {
                return Ok(r);
            }
            shift += 7;
            if shift > 63 {
                return Err("bad varint".into());
            }
        }
    }
    fn next(&mut self) -> Result<Option<(u32, Field<'a>)>, String> {
        if self.i >= self.b.len() {
            return Ok(None);
        }
        let key = self.varint()?;
        let field = (key >> 3) as u32;
        let f = match key & 7 {
            0 => Field::Varint(self.varint()?),
            2 => {
                let len = self.varint()? as usize;
                let end = self.i.checked_add(len).filter(|&e| e <= self.b.len()).ok_or("truncated field")?;
                let s = &self.b[self.i..end];
                self.i = end;
                Field::Bytes(s)
            }
            5 => {
                self.i += 4;
                Field::Fixed
            }
            1 => {
                self.i += 8;
                Field::Fixed
            }
            w => return Err(format!("unsupported protobuf wire type {w}")),
        };
        Ok(Some((field, f)))
    }
}

struct TensorRef<'a> {
    dims: Vec<usize>,
    raw: &'a [u8],
    /// (offset, length) into the external data file, for models saved with
    /// `model.onnx_data` next to the graph.
    external: Option<(usize, usize)>,
    dtype: u64,
}

fn read_tensor(b: &[u8]) -> Result<(String, TensorRef<'_>), String> {
    let mut pb = Pb::new(b);
    let mut name = String::new();
    let mut dims = Vec::new();
    let mut raw: &[u8] = &[];
    let mut dtype = 0u64;
    let (mut ext_off, mut ext_len, mut external) = (0usize, 0usize, false);
    while let Some((f, v)) = pb.next()? {
        match (f, v) {
            (13, Field::Bytes(kv)) => {
                let mut q = Pb::new(kv);
                let (mut k, mut val) = (String::new(), String::new());
                while let Some((kf, kv2)) = q.next()? {
                    if let Field::Bytes(b) = kv2 {
                        let t = String::from_utf8_lossy(b).into_owned();
                        if kf == 1 { k = t } else if kf == 2 { val = t }
                    }
                }
                match k.as_str() {
                    "offset" => ext_off = val.parse().unwrap_or(0),
                    "length" => ext_len = val.parse().unwrap_or(0),
                    "location" => external = true,
                    _ => {}
                }
            }
            (1, Field::Varint(d)) => dims.push(d as usize),
            (1, Field::Bytes(packed)) => {
                let mut q = Pb::new(packed);
                while q.i < packed.len() {
                    dims.push(q.varint()? as usize);
                }
            }
            (2, Field::Varint(t)) => dtype = t,
            (8, Field::Bytes(s)) => name = String::from_utf8_lossy(s).into_owned(),
            (9, Field::Bytes(s)) => raw = s,
            _ => {}
        }
    }
    if dtype != 1 && dtype != 10 {
        // Only float32/float16 tensors are weights we read; others (int64
        // position ids) come back empty.
        raw = &[];
        external = false;
    }
    let external = external.then_some((ext_off, ext_len));
    Ok((name, TensorRef { dims, raw, external, dtype }))
}

fn floats(raw: &[u8]) -> Vec<f32> {
    raw.chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// IEEE half to f32 (for fp16 weight files).
fn f16_to_f32(h: u16) -> f32 {
    let sign = ((h >> 15) as u32) << 31;
    let exp = ((h >> 10) & 0x1f) as u32;
    let frac = (h & 0x3ff) as u32;
    let bits = match exp {
        0 if frac == 0 => sign,
        0 => {
            // subnormal: normalize
            let mut e = 127 - 15 + 1;
            let mut f = frac;
            while f & 0x400 == 0 {
                f <<= 1;
                e -= 1;
            }
            sign | ((e as u32) << 23) | ((f & 0x3ff) << 13)
        }
        31 => sign | 0x7f80_0000 | (frac << 13),
        _ => sign | ((exp + 127 - 15) << 23) | (frac << 13),
    };
    f32::from_bits(bits)
}

fn decode(raw: &[u8], dtype: u64) -> Vec<f32> {
    if dtype == 10 {
        raw.chunks_exact(2).map(|c| f16_to_f32(u16::from_le_bytes([c[0], c[1]]))).collect()
    } else {
        floats(raw)
    }
}

struct Linear {
    w: Vec<f32>, // [in, out], row-major (ONNX MatMul layout)
    b: Vec<f32>,
    inp: usize,
    out: usize,
}

struct Norm {
    g: Vec<f32>,
    b: Vec<f32>,
}

struct Layer {
    q: Linear,
    k: Linear,
    v: Linear,
    o: Linear,
    ln1: Norm,
    up: Linear,
    down: Linear,
    ln2: Norm,
}

pub struct Model {
    word: WordTable,
    pos: Vec<f32>,
    typ: Vec<f32>,
    ln: Norm,
    layers: Vec<Layer>,
    hidden: usize,
    heads: usize,
    eps: f32,
}

/// The word-embedding matrix stays in the mapped file: only the rows of
/// tokens actually seen are paged in.
struct WordTable {
    map: Mmap,
    off: usize,
    rows: usize,
    dtype: u64,
}

struct Init {
    dims: Vec<usize>,
    /// 0 = inside model.onnx, 1 = in the external data file.
    file: u8,
    off: usize,
    len: usize,
    dtype: u64,
}

impl Model {
    pub fn load(dir: &Path) -> Result<Self, String> {
        let path = dir.join("onnx").join("model.onnx");
        let file = File::open(&path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        // SAFETY: model files are only read; nothing modifies them while mapped.
        let map = unsafe { Mmap::map(&file) }.map_err(|e| format!("cannot map model: {e}"))?;
        let cfg: serde_json::Value = std::fs::read_to_string(dir.join("config.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(serde_json::Value::Null);
        let heads = cfg["num_attention_heads"].as_u64().unwrap_or(12) as usize;
        let eps = cfg["layer_norm_eps"].as_f64().unwrap_or(1e-12) as f32;

        let base = map.as_ptr() as usize;
        let mut inits: Vec<(String, Init)> = Vec::new();
        let mut matmul: Vec<(String, String)> = Vec::new();
        {
            let mut top = Pb::new(&map[..]);
            let mut graph: &[u8] = &[];
            while let Some((f, v)) = top.next()? {
                if let (7, Field::Bytes(g)) = (f, v) {
                    graph = g;
                }
            }
            let mut g = Pb::new(graph);
            while let Some((f, v)) = g.next()? {
                match (f, v) {
                    (5, Field::Bytes(t)) => {
                        let (name, tr) = read_tensor(t)?;
                        let init = match tr.external {
                            Some((off, len)) => Init { dims: tr.dims, file: 1, off, len, dtype: tr.dtype },
                            None => Init {
                                dims: tr.dims,
                                file: 0,
                                off: tr.raw.as_ptr() as usize - base,
                                len: tr.raw.len(),
                                dtype: tr.dtype,
                            },
                        };
                        inits.push((name, init));
                    }
                    (1, Field::Bytes(n)) => {
                        let mut np = Pb::new(n);
                        let (mut name, mut op) = (String::new(), String::new());
                        let mut inputs = Vec::new();
                        while let Some((nf, nv)) = np.next()? {
                            if let Field::Bytes(s) = nv {
                                let s = String::from_utf8_lossy(s).into_owned();
                                match nf {
                                    1 => inputs.push(s),
                                    3 => name = s,
                                    4 => op = s,
                                    _ => {}
                                }
                            }
                        }
                        if op == "MatMul" && inputs.len() == 2 {
                            matmul.push((name, inputs[1].clone()));
                        }
                    }
                    _ => {}
                }
            }
        }
        let ext = if inits.iter().any(|(_, i)| i.file == 1) {
            let p = dir.join("onnx").join("model.onnx_data");
            let f = File::open(&p).map_err(|e| format!("cannot open {}: {e}", p.display()))?;
            // SAFETY: as above, read-only.
            Some(unsafe { Mmap::map(&f) }.map_err(|e| format!("cannot map model data: {e}"))?)
        } else {
            None
        };

        // Exports differ in prefixes ("0.auto_model.", "/0/auto_model"), so
        // names are matched by suffix.
        let find_init = |suffix: &str| -> Option<&Init> {
            inits
                .iter()
                .find(|(n, _)| n == suffix || n.ends_with(&format!(".{suffix}")) || n.ends_with(&format!("/{suffix}")))
                .map(|(_, i)| i)
        };
        let bytes = |i: &Init| -> Result<&[u8], String> {
            let src: &[u8] = if i.file == 0 { &map[..] } else { ext.as_deref().ok_or("missing model.onnx_data")? };
            src.get(i.off..i.off + i.len).ok_or_else(|| "tensor outside its file".to_string())
        };
        let get = |name: &str| -> Result<(Vec<usize>, Vec<f32>), String> {
            let i = find_init(name).ok_or(format!("model.onnx lacks {name}"))?;
            if i.len == 0 {
                return Err(format!("model.onnx tensor {name} is not float data"));
            }
            Ok((i.dims.clone(), decode(bytes(i)?, i.dtype)))
        };
        let vec_of = |name: &str| get(name).map(|(_, v)| v);
        let weight_for = |node_suffix: &str| -> Option<String> {
            matmul.iter().find(|(n, _)| n.ends_with(node_suffix)).map(|(_, w)| w.clone())
        };
        let linear = |node: &str, bias: &str| -> Result<Linear, String> {
            let wname = weight_for(node).ok_or(format!("model.onnx lacks node {node}"))?;
            let i = inits
                .iter()
                .find(|(n, _)| *n == wname)
                .map(|(_, i)| i)
                .ok_or(format!("model.onnx lacks {wname}"))?;
            if i.dims.len() != 2 {
                return Err(format!("{wname} is not a matrix"));
            }
            Ok(Linear { w: decode(bytes(i)?, i.dtype), b: vec_of(bias)?, inp: i.dims[0], out: i.dims[1] })
        };
        let norm = |prefix: &str| -> Result<Norm, String> {
            Ok(Norm { g: vec_of(&format!("{prefix}.weight"))?, b: vec_of(&format!("{prefix}.bias"))? })
        };

        let wi = find_init("embeddings.word_embeddings.weight").ok_or("model.onnx lacks word embeddings")?;
        let (hidden, rows, woff, wfile, wdtype) = (wi.dims[1], wi.dims[0], wi.off, wi.file, wi.dtype);
        let mut layers = Vec::new();
        for l in 0.. {
            let node = |part: &str| format!("encoder/layer.{l}/{part}/MatMul");
            if weight_for(&node("attention/self/query")).is_none() {
                break;
            }
            let bias = |part: &str| format!("encoder.layer.{l}.{part}.bias");
            layers.push(Layer {
                q: linear(&node("attention/self/query"), &bias("attention.self.query"))?,
                k: linear(&node("attention/self/key"), &bias("attention.self.key"))?,
                v: linear(&node("attention/self/value"), &bias("attention.self.value"))?,
                o: linear(&node("attention/output/dense"), &bias("attention.output.dense"))?,
                ln1: norm(&format!("encoder.layer.{l}.attention.output.LayerNorm"))?,
                up: linear(&node("intermediate/dense"), &bias("intermediate.dense"))?,
                down: linear(&node("output/dense"), &bias("output.dense"))?,
                ln2: norm(&format!("encoder.layer.{l}.output.LayerNorm"))?,
            });
        }
        if layers.is_empty() || hidden % heads != 0 {
            return Err("model.onnx is not a BERT encoder this build can run".into());
        }
        let pos = vec_of("embeddings.position_embeddings.weight")?;
        let typ = vec_of("embeddings.token_type_embeddings.weight")?;
        let ln = norm("embeddings.LayerNorm")?;
        let wmap = if wfile == 0 { map } else { ext.ok_or("missing model.onnx_data")? };
        Ok(Model {
            word: WordTable { map: wmap, off: woff, rows, dtype: wdtype },
            pos,
            typ,
            ln,
            layers,
            hidden,
            heads,
            eps,
        })
    }

    /// Load a BERT encoder from a Hugging Face `model.safetensors`
    /// (PyTorch layout: Linear weights are [out × in] and get transposed).
    pub fn load_safetensors(dir: &Path) -> Result<Self, String> {
        let path = dir.join("model.safetensors");
        let file = File::open(&path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        // SAFETY: model files are only read; nothing modifies them while mapped.
        let map = unsafe { Mmap::map(&file) }.map_err(|e| format!("cannot map model: {e}"))?;
        if map.len() < 8 {
            return Err("safetensors file too short".into());
        }
        let hl = u64::from_le_bytes(map[..8].try_into().expect("8 bytes")) as usize;
        let header: serde_json::Value = serde_json::from_slice(map.get(8..8 + hl).ok_or("bad safetensors header")?)
            .map_err(|e| format!("bad safetensors header: {e}"))?;
        let data_start = 8 + hl;
        let cfg: serde_json::Value = std::fs::read_to_string(dir.join("config.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(serde_json::Value::Null);
        let heads = cfg["num_attention_heads"].as_u64().unwrap_or(12) as usize;
        let eps = cfg["layer_norm_eps"].as_f64().unwrap_or(1e-12) as f32;
        let obj = header.as_object().ok_or("bad safetensors header")?;
        let entry = |suffix: &str| -> Option<(Vec<usize>, usize, usize, u64)> {
            let (_, t) = obj.iter().find(|(k, _)| *k == suffix || k.ends_with(&format!(".{suffix}")))?;
            let shape: Vec<usize> = t["shape"].as_array()?.iter().filter_map(|v| v.as_u64().map(|x| x as usize)).collect();
            let offs = t["data_offsets"].as_array()?;
            let a = offs[0].as_u64()? as usize + data_start;
            let b = offs[1].as_u64()? as usize + data_start;
            let dtype = match t["dtype"].as_str()? {
                "F32" => 1,
                "F16" => 10,
                _ => return None,
            };
            Some((shape, a, b, dtype))
        };
        let get = |name: &str| -> Result<(Vec<usize>, Vec<f32>), String> {
            let (shape, a, b, dt) = entry(name).ok_or(format!("model.safetensors lacks {name}"))?;
            Ok((shape, decode(map.get(a..b).ok_or("tensor outside file")?, dt)))
        };
        let vec_of = |name: &str| get(name).map(|(_, v)| v);
        let linear = |prefix: &str| -> Result<Linear, String> {
            let (shape, w) = get(&format!("{prefix}.weight"))?;
            if shape.len() != 2 {
                return Err(format!("{prefix}.weight is not a matrix"));
            }
            let (out, inp) = (shape[0], shape[1]);
            let mut t = vec![0f32; inp * out];
            for o in 0..out {
                for i in 0..inp {
                    t[i * out + o] = w[o * inp + i];
                }
            }
            Ok(Linear { w: t, b: vec_of(&format!("{prefix}.bias"))?, inp, out })
        };
        let norm = |prefix: &str| -> Result<Norm, String> {
            Ok(Norm { g: vec_of(&format!("{prefix}.weight"))?, b: vec_of(&format!("{prefix}.bias"))? })
        };
        let (wshape, woff, _, wdtype) = entry("embeddings.word_embeddings.weight").ok_or("model lacks word embeddings")?;
        let hidden = wshape[1];
        let mut layers = Vec::new();
        for l in 0.. {
            let p = format!("encoder.layer.{l}");
            if entry(&format!("{p}.attention.self.query.weight")).is_none() {
                break;
            }
            layers.push(Layer {
                q: linear(&format!("{p}.attention.self.query"))?,
                k: linear(&format!("{p}.attention.self.key"))?,
                v: linear(&format!("{p}.attention.self.value"))?,
                o: linear(&format!("{p}.attention.output.dense"))?,
                ln1: norm(&format!("{p}.attention.output.LayerNorm"))?,
                up: linear(&format!("{p}.intermediate.dense"))?,
                down: linear(&format!("{p}.output.dense"))?,
                ln2: norm(&format!("{p}.output.LayerNorm"))?,
            });
        }
        if layers.is_empty() || hidden % heads != 0 {
            return Err("model.safetensors is not a BERT encoder this build can run".into());
        }
        let pos = vec_of("embeddings.position_embeddings.weight")?;
        let typ = vec_of("embeddings.token_type_embeddings.weight")?;
        let ln = norm("embeddings.LayerNorm")?;
        Ok(Model {
            word: WordTable { map, off: woff, rows: wshape[0], dtype: wdtype },
            pos,
            typ,
            ln,
            layers,
            hidden,
            heads,
            eps,
        })
    }

    pub fn hidden(&self) -> usize {
        self.hidden
    }

    fn word_row(&self, id: u32, out: &mut [f32]) {
        let w = &self.word;
        let id = (id as usize).min(w.rows - 1);
        let width = if w.dtype == 10 { 2 } else { 4 };
        let start = w.off + id * self.hidden * width;
        let raw = &w.map[start..start + self.hidden * width];
        out.copy_from_slice(&decode(raw, w.dtype));
    }

    /// Final hidden states [n × hidden] for a token sequence.
    pub fn hidden_states(&self, ids: &[u32]) -> Vec<f32> {
        let n = ids.len();
        let h = self.hidden;
        let mut x = vec![0f32; n * h];
        let mut row = vec![0f32; h];
        for (t, &id) in ids.iter().enumerate() {
            self.word_row(id, &mut row);
            let p = &self.pos[t * h..(t + 1) * h];
            let ty = &self.typ[..h];
            let dst = &mut x[t * h..(t + 1) * h];
            for j in 0..h {
                dst[j] = (row[j] + ty[j]) + p[j];
            }
        }
        layer_norm(&mut x, h, &self.ln, self.eps);

        let heads = self.heads;
        let hd = h / heads;
        let scale = (hd as f32).sqrt();
        let mut q = vec![0f32; n * h];
        let mut k = vec![0f32; n * h];
        let mut v = vec![0f32; n * h];
        let mut ctx = vec![0f32; n * h];
        let mut scores = vec![0f32; n * n];
        let mut tmp = vec![0f32; n * h];
        for layer in &self.layers {
            linear(&x, n, &layer.q, &mut q);
            linear(&x, n, &layer.k, &mut k);
            linear(&x, n, &layer.v, &mut v);
            for hh in 0..heads {
                let off = hh * hd;
                sgemm(true, n, n, hd, &q[off..], h, &k[off..], h, &mut scores, n);
                for r in 0..n {
                    let s = &mut scores[r * n..(r + 1) * n];
                    let mut mx = f32::NEG_INFINITY;
                    for val in s.iter_mut() {
                        *val /= scale;
                        if *val > mx {
                            mx = *val;
                        }
                    }
                    let mut sum = 0f32;
                    for val in s.iter_mut() {
                        *val = (*val - mx).exp();
                        sum += *val;
                    }
                    for val in s.iter_mut() {
                        *val /= sum;
                    }
                }
                sgemm(false, n, hd, n, &scores, n, &v[off..], h, &mut ctx[off..], h);
            }
            linear(&ctx, n, &layer.o, &mut tmp);
            for (t, xv) in tmp.iter_mut().zip(x.iter()) {
                *t += *xv;
            }
            std::mem::swap(&mut x, &mut tmp);
            layer_norm(&mut x, h, &layer.ln1, self.eps);

            let inter = layer.up.out;
            let mut up = vec![0f32; n * inter];
            linear(&x, n, &layer.up, &mut up);
            for u in up.iter_mut() {
                let e = erf(*u / std::f32::consts::SQRT_2);
                *u = (*u * (e + 1.0)) * 0.5;
            }
            linear(&up, n, &layer.down, &mut tmp);
            for (t, xv) in tmp.iter_mut().zip(x.iter()) {
                *t += *xv;
            }
            std::mem::swap(&mut x, &mut tmp);
            layer_norm(&mut x, h, &layer.ln2, self.eps);
        }
        x
    }
}

fn layer_norm(x: &mut [f32], h: usize, n: &Norm, eps: f32) {
    for row in x.chunks_exact_mut(h) {
        let mean = row.iter().sum::<f32>() / h as f32;
        let var = row.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / h as f32;
        let denom = (var + eps).sqrt();
        for (j, v) in row.iter_mut().enumerate() {
            *v = ((*v - mean) / denom) * n.g[j] + n.b[j];
        }
    }
}

/// y = x·W + b for `n` rows.
fn linear(x: &[f32], n: usize, l: &Linear, y: &mut [f32]) {
    sgemm(false, n, l.out, l.inp, x, l.inp, &l.w, l.out, y, l.out);
    for row in y[..n * l.out].chunks_exact_mut(l.out) {
        for (v, b) in row.iter_mut().zip(l.b.iter()) {
            *v = *b + *v;
        }
    }
}

fn erf(x: f32) -> f32 {
    extern "C" {
        fn erff(x: f32) -> f32;
    }
    // SAFETY: erff is a pure C math function from the platform libm.
    unsafe { erff(x) }
}

/// Force the portable maths path (used on Windows; set on macOS to test it).
fn portable_math() -> bool {
    use std::sync::OnceLock;
    static P: OnceLock<bool> = OnceLock::new();
    *P.get_or_init(|| {
        cfg!(not(target_os = "macos"))
            || std::env::var("THINKTANK_PORTABLE_MATH").is_ok_and(|v| v == "1")
    })
}

/// Row-major C[m×n] = A[m×k] · op(B), where op(B) is B[k×n], or Bᵀ with
/// B stored [n×k] when `tb`.
#[allow(clippy::too_many_arguments)]
fn sgemm(tb: bool, m: usize, n: usize, k: usize, a: &[f32], lda: usize, b: &[f32], ldb: usize, c: &mut [f32], ldc: usize) {
    // Bounds every access must stay inside (also guards the C call).
    assert!(m > 0 && n > 0 && k > 0);
    assert!(a.len() >= (m - 1) * lda + k);
    let b_need = if tb { (n - 1) * ldb + k } else { (k - 1) * ldb + n };
    assert!(b.len() >= b_need);
    assert!(c.len() >= (m - 1) * ldc + n);
    if portable_math() {
        return sgemm_portable(tb, m, n, k, a, lda, b, ldb, c, ldc);
    }
    #[cfg(target_os = "macos")]
    {
        #[link(name = "Accelerate", kind = "framework")]
        extern "C" {
            fn cblas_sgemm(
                order: i32, ta: i32, tb: i32, m: i32, n: i32, k: i32, alpha: f32,
                a: *const f32, lda: i32, b: *const f32, ldb: i32, beta: f32, c: *mut f32, ldc: i32,
            );
        }
        const ROW_MAJOR: i32 = 101;
        const NO_TRANS: i32 = 111;
        const TRANS: i32 = 112;
        // SAFETY: the asserts above keep every access inside the slices.
        unsafe {
            cblas_sgemm(
                ROW_MAJOR, NO_TRANS, if tb { TRANS } else { NO_TRANS },
                m as i32, n as i32, k as i32, 1.0,
                a.as_ptr(), lda as i32, b.as_ptr(), ldb as i32, 0.0, c.as_mut_ptr(), ldc as i32,
            );
        }
    }
}

/// Pure-Rust GEMM written so the compiler vectorizes the inner loops
/// (contiguous rows, eight independent accumulators for dot products).
#[allow(clippy::too_many_arguments)]
fn sgemm_portable(tb: bool, m: usize, n: usize, k: usize, a: &[f32], lda: usize, b: &[f32], ldb: usize, c: &mut [f32], ldc: usize) {
    if tb {
        for i in 0..m {
            let ai = &a[i * lda..i * lda + k];
            for j in 0..n {
                let bj = &b[j * ldb..j * ldb + k];
                let mut acc = [0f32; 8];
                let chunks = k / 8;
                for q in 0..chunks {
                    let (x, y) = (&ai[q * 8..q * 8 + 8], &bj[q * 8..q * 8 + 8]);
                    for l in 0..8 {
                        acc[l] += x[l] * y[l];
                    }
                }
                let mut sum = acc.iter().sum::<f32>();
                for p in chunks * 8..k {
                    sum += ai[p] * bj[p];
                }
                c[i * ldc + j] = sum;
            }
        }
    } else {
        // Blocks of 4 rows share each streamed row of B.
        let mut i = 0;
        while i < m {
            let rows = (m - i).min(4);
            for r in 0..rows {
                c[(i + r) * ldc..(i + r) * ldc + n].iter_mut().for_each(|v| *v = 0.0);
            }
            for p in 0..k {
                let bp = &b[p * ldb..p * ldb + n];
                for r in 0..rows {
                    let av = a[(i + r) * lda + p];
                    if av == 0.0 {
                        continue;
                    }
                    let cr = &mut c[(i + r) * ldc..(i + r) * ldc + n];
                    for (cv, bv) in cr.iter_mut().zip(bp) {
                        *cv += av * bv;
                    }
                }
            }
            i += rows;
        }
    }
}

// ---------------------------------------------------------------------------
// Sentence embedder: tokenizer + encoder + pooling (+ optional projection)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pooling {
    Mean,
    Cls,
}

/// A sentence-transformers Dense layer (PyTorch Linear: weight [out × in]).
struct Dense {
    w: Vec<f32>,
    b: Vec<f32>,
    inp: usize,
    out: usize,
}

fn read_safetensors_linear(path: &Path) -> Result<Dense, String> {
    let raw = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if raw.len() < 8 {
        return Err("safetensors file too short".into());
    }
    let hl = u64::from_le_bytes(raw[..8].try_into().expect("8 bytes")) as usize;
    let header: serde_json::Value = serde_json::from_slice(raw.get(8..8 + hl).ok_or("bad safetensors header")?)
        .map_err(|e| format!("bad safetensors header: {e}"))?;
    let body = &raw[8 + hl..];
    let tensor = |suffix: &str| -> Result<(Vec<usize>, Vec<f32>), String> {
        let (_, t) = header
            .as_object()
            .and_then(|o| o.iter().find(|(k, _)| k.ends_with(suffix)))
            .ok_or(format!("Dense layer lacks {suffix}"))?;
        let shape: Vec<usize> = t["shape"].as_array().ok_or("no shape")?.iter().filter_map(|v| v.as_u64().map(|x| x as usize)).collect();
        let offs = t["data_offsets"].as_array().ok_or("no offsets")?;
        let (a, b) = (offs[0].as_u64().unwrap_or(0) as usize, offs[1].as_u64().unwrap_or(0) as usize);
        let bytes = body.get(a..b).ok_or("tensor outside file")?;
        let data = match t["dtype"].as_str() {
            Some("F32") => floats(bytes),
            Some("F16") => decode(bytes, 10),
            other => return Err(format!("unsupported Dense dtype {other:?}")),
        };
        Ok((shape, data))
    };
    let (ws, w) = tensor("weight")?;
    let (_, b) = tensor("bias")?;
    if ws.len() != 2 {
        return Err("Dense weight is not a matrix".into());
    }
    Ok(Dense { out: ws[0], inp: ws[1], w, b })
}

pub struct Embedder {
    tok: Tokenizer,
    model: Model,
    pooling: Pooling,
    dense: Option<Dense>,
    query_prompt: String,
    /// "Xenova/all-MiniLM-L6-v2" style name, for meta and logs.
    pub name: String,
}

impl Embedder {
    /// Load a model folder laid out like a sentence-transformers export with
    /// an `onnx/` subfolder (the transformers.js cache layout).
    pub fn load(dir: &Path) -> Result<Self, String> {
        let read_json = |p: PathBuf| -> serde_json::Value {
            std::fs::read_to_string(p)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or(serde_json::Value::Null)
        };
        let pool_cfg = read_json(dir.join("1_Pooling").join("config.json"));
        let pooling = if pool_cfg["pooling_mode_cls_token"].as_bool() == Some(true) {
            Pooling::Cls
        } else {
            Pooling::Mean
        };
        let st_cfg = read_json(dir.join("config_sentence_transformers.json"));
        let query_prompt = st_cfg["prompts"]["query"].as_str().unwrap_or("").to_string();
        let dense_path = dir.join("2_Dense").join("model.safetensors");
        let dense = if dense_path.exists() { Some(read_safetensors_linear(&dense_path)?) } else { None };
        // Prefer standard safetensors weights when the folder has them (ONNX
        // exports differ in naming and op fusion); else read the ONNX file.
        let model = if dir.join("model.safetensors").exists() {
            Model::load_safetensors(dir)?
        } else {
            Model::load(dir)?
        };
        if let Some(d) = &dense {
            if d.inp != model.hidden() {
                return Err(format!("Dense layer expects {} inputs, model gives {}", d.inp, model.hidden()));
            }
        }
        let name = dir
            .components()
            .rev()
            .take(2)
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("/");
        Ok(Self { tok: Tokenizer::load(dir)?, model, pooling, dense, query_prompt, name })
    }

    pub fn dim(&self) -> usize {
        self.dense.as_ref().map_or(self.model.hidden(), |d| d.out)
    }

    /// Embedding of a stored text (no prompt).
    pub fn embed(&self, text: &str) -> Vec<f32> {
        self.encode(text)
    }

    /// Embedding of a search query (with the model's query prompt, if any).
    pub fn embed_query(&self, text: &str) -> Vec<f32> {
        if self.query_prompt.is_empty() {
            self.encode(text)
        } else {
            self.encode(&format!("{}{text}", self.query_prompt))
        }
    }

    fn encode(&self, text: &str) -> Vec<f32> {
        let ids = self.tok.encode(text);
        let n = ids.len();
        let h = self.model.hidden();
        let x = self.model.hidden_states(&ids);
        // Pool, summing in f64 like transformers.js.
        let pooled: Vec<f32> = match self.pooling {
            Pooling::Cls => x[..h].to_vec(),
            Pooling::Mean => {
                let mut acc = vec![0f64; h];
                for t in 0..n {
                    for j in 0..h {
                        acc[j] += x[t * h + j] as f64;
                    }
                }
                acc.iter().map(|s| (s / n as f64) as f32).collect()
            }
        };
        let v = match &self.dense {
            Some(d) => (0..d.out)
                .map(|o| {
                    let row = &d.w[o * d.inp..(o + 1) * d.inp];
                    let mut s = 0f32;
                    for (w, p) in row.iter().zip(&pooled) {
                        s += w * p;
                    }
                    s + d.b[o]
                })
                .collect(),
            None => pooled,
        };
        let norm = v.iter().map(|&a| (a as f64) * (a as f64)).sum::<f64>().sqrt();
        if norm == 0.0 {
            return v;
        }
        v.iter().map(|&a| ((a as f64) / norm) as f32).collect()
    }

    pub fn token_ids(&self, text: &str) -> Vec<u32> {
        self.tok.encode(text)
    }
}

/// The raw little-endian bytes sqlite-vec expects for a float[N] column.
pub fn to_blob(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

pub fn from_blob(b: &[u8]) -> Vec<f32> {
    floats(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_floats() {
        assert_eq!(f16_to_f32(0x3C00), 1.0);
        assert_eq!(f16_to_f32(0xC000), -2.0);
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert!((f16_to_f32(0x3555) - 0.333_251_95).abs() < 1e-6);
    }

    #[test]
    fn portable_gemm_matches_naive() {
        let (m, n, k) = (5, 7, 13);
        let a: Vec<f32> = (0..m * k).map(|i| (i as f32 * 0.37).sin()).collect();
        let b: Vec<f32> = (0..k * n).map(|i| (i as f32 * 0.11).cos()).collect();
        let mut c = vec![0f32; m * n];
        sgemm_portable(false, m, n, k, &a, k, &b, n, &mut c, n);
        for i in 0..m {
            for j in 0..n {
                let want: f32 = (0..k).map(|p| a[i * k + p] * b[p * n + j]).sum();
                assert!((c[i * n + j] - want).abs() < 1e-4);
            }
        }
        // Transposed B: B stored [n × k].
        let bt: Vec<f32> = (0..n * k).map(|i| (i as f32 * 0.07).sin()).collect();
        sgemm_portable(true, m, n, k, &a, k, &bt, k, &mut c, n);
        for i in 0..m {
            for j in 0..n {
                let want: f32 = (0..k).map(|p| a[i * k + p] * bt[j * k + p]).sum();
                assert!((c[i * n + j] - want).abs() < 1e-4);
            }
        }
    }
}
