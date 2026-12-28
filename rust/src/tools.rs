//! The MCP tools. The five memory tools are ported from
//! packages/mcp-server/src/server.ts and return the reply text exactly as the
//! Node version formats it; `format: "json"` returns structured JSON instead.

use crate::embed::Embedder;
use crate::extract::{chat_candidates, note_candidates, Candidate};
use crate::format::{
    clip, format_line, rank_for_resume, render_with_related, LineOpts, DEFAULT_TOKEN_BUDGET,
    RESUME_LINE_MAX_CHARS,
};
use crate::js::now_ms;
use crate::ledger::{self, Ident};
use crate::redact::redact_secrets;
use crate::store::{Event, Memory, Outcome, Res, Space, Store, Thresholds, Vecs};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

pub const RESUME_MIN_SCOPED: usize = 5;
pub const SEARCH_MIN_SCOPED: usize = 3;

/// LRU of query embeddings (agents repeat the same searches), keyed by the
/// model and the query as the tokenizer sees it: both models lowercase, and
/// runs of spaces, tabs and newlines make the same tokens as one space.
struct QCache {
    map: HashMap<(Space, String), (Vec<f32>, u64)>,
    order: VecDeque<((Space, String), u64)>,
    tick: u64,
}

impl QCache {
    const CAP: usize = 1024;

    fn key(space: Space, text: &str) -> (Space, String) {
        let t: Vec<&str> = text.split([' ', '\t', '\n', '\r']).filter(|w| !w.is_empty()).collect();
        (space, t.join(" ").to_lowercase())
    }

    fn get(&mut self, k: &(Space, String)) -> Option<Vec<f32>> {
        self.tick += 1;
        let tick = self.tick;
        let (v, t) = self.map.get_mut(k)?;
        *t = tick;
        self.order.push_back((k.clone(), tick));
        Some(v.clone())
    }

    fn put(&mut self, k: (Space, String), v: Vec<f32>) {
        self.tick += 1;
        self.order.push_back((k.clone(), self.tick));
        self.map.insert(k, (v, self.tick));
        // Evict least recently used: skip queue entries a later use made stale.
        while self.map.len() > Self::CAP {
            let Some((old, t)) = self.order.pop_front() else { break };
            if self.map.get(&old).is_some_and(|(_, last)| *last == t) {
                self.map.remove(&old);
            }
        }
        if self.order.len() > Self::CAP * 8 {
            let live: Vec<((Space, String), u64)> = self.order.drain(..).filter(|(k, t)| self.map.get(k).is_some_and(|(_, last)| last == t)).collect();
            self.order.extend(live);
        }
    }
}

/// Everything the daemon holds once for all sessions.
pub struct Brain {
    pub store: Mutex<Store>,
    /// Read-only connections so searches from many sessions run in parallel
    /// (WAL lets readers proceed while the one writer writes).
    readers: Vec<Mutex<Store>>,
    next_reader: std::sync::atomic::AtomicUsize,
    pub minilm_dir: PathBuf,
    pub leaf_dir: PathBuf,
    minilm: OnceLock<Result<Arc<Embedder>, String>>,
    leaf: OnceLock<Result<Arc<Embedder>, String>>,
    qcache: Mutex<QCache>,
    /// THINKTANK_EMBED=minilm|leaf pins the search space (parity tests).
    pub forced: Option<Space>,
    /// The vector index and row cache the read connections share (daemon only).
    accel: Option<Arc<crate::vindex::Accel>>,
    /// Each session's latest step from the step hook (memory only).
    pub steps: Mutex<HashMap<String, crate::ui::Step>>,
}

impl Brain {
    pub fn new(store: Store, mut readers: Vec<Store>, minilm_dir: PathBuf, leaf_dir: PathBuf) -> Self {
        let forced = match std::env::var("THINKTANK_EMBED").ok().as_deref() {
            Some("minilm") => Some(Space::MiniLm),
            Some("leaf") => Some(Space::Leaf),
            _ => None,
        };
        let accel = (!readers.is_empty()).then(|| crate::vindex::Accel::new(store.db_path.clone(), store.alias_path().to_path_buf()));
        for r in &mut readers {
            r.accel = accel.clone();
        }
        Self {
            accel,
            steps: Mutex::new(HashMap::new()),
            store: Mutex::new(store),
            readers: readers.into_iter().map(Mutex::new).collect(),
            next_reader: std::sync::atomic::AtomicUsize::new(0),
            minilm_dir,
            leaf_dir,
            minilm: OnceLock::new(),
            leaf: OnceLock::new(),
            qcache: Mutex::new(QCache { map: HashMap::new(), order: VecDeque::new(), tick: 0 }),
            forced,
        }
    }

    pub fn store(&self) -> std::sync::MutexGuard<'_, Store> {
        let mut g = self.store.lock().unwrap_or_else(|p| p.into_inner());
        g.reload_aliases();
        g
    }

    /// A connection for reads: a free pool connection, else the next one in
    /// turn (or the writer when there is no pool).
    pub fn reader(&self) -> std::sync::MutexGuard<'_, Store> {
        if self.readers.is_empty() {
            return self.store();
        }
        for r in &self.readers {
            if let Ok(mut g) = r.try_lock() {
                g.reload_aliases();
                return g;
            }
        }
        let i = self.next_reader.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % self.readers.len();
        let mut g = self.readers[i].lock().unwrap_or_else(|p| p.into_inner());
        g.reload_aliases();
        g
    }

    /// Mark the caller as alive on the board (a short write).
    pub fn touch(&self, who: &Ident, project: Option<&str>) {
        let _ = ledger::touch(&self.store().conn, who, project);
    }

    pub fn embedder(&self, space: Space) -> Res<Arc<Embedder>> {
        let (cell, dir) = match space {
            Space::MiniLm => (&self.minilm, &self.minilm_dir),
            Space::Leaf => (&self.leaf, &self.leaf_dir),
        };
        cell.get_or_init(|| Embedder::load(dir).map(Arc::new)).clone()
    }

    pub fn leaf_available(&self) -> bool {
        self.leaf_dir.join("onnx").join("model.onnx").exists() && self.embedder(Space::Leaf).is_ok()
    }

    /// The space searches and dedupe use: pinned by env, else `tt_meta.embed_primary`.
    pub fn primary(&self) -> Space {
        if let Some(s) = self.forced {
            return s;
        }
        let want = ledger::meta_get(&self.store().conn, "embed_primary");
        if want.as_deref() == Some("leaf") && self.leaf_available() {
            Space::Leaf
        } else {
            Space::MiniLm
        }
    }

    /// Keep writing MiniLM vectors so v1.0.0 still finds rows v2 wrote.
    pub fn compat_v1(&self) -> bool {
        ledger::meta_get(&self.store().conn, "compat_v1").as_deref() != Some("0")
    }

    pub fn accel(&self) -> Option<&Arc<crate::vindex::Accel>> {
        self.accel.as_ref()
    }

    pub fn embed_query(&self, space: Space, text: &str) -> Res<Vec<f32>> {
        let key = QCache::key(space, text);
        if let Some(v) = self.qcache.lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
            return Ok(v);
        }
        let v = self.embedder(space)?.embed_query(text);
        self.qcache.lock().unwrap_or_else(|p| p.into_inner()).put(key, v.clone());
        Ok(v)
    }

    pub fn embed_doc(&self, space: Space, text: &str) -> Res<Vec<f32>> {
        Ok(self.embedder(space)?.embed(text))
    }

    pub fn embed_doc_primary(&self, text: &str) -> Res<Vec<f32>> {
        self.embed_doc(self.primary(), text)
    }

    /// Vectors for a stored text: the primary space always, MiniLM while
    /// compat_v1 is on, and the new model whenever it is installed.
    pub fn doc_vecs(&self, text: &str) -> Res<Vecs> {
        let primary = self.primary();
        let mut v = Vecs::default();
        if primary == Space::MiniLm || self.compat_v1() {
            v.minilm = Some(self.embed_doc(Space::MiniLm, text)?);
        }
        if primary == Space::Leaf || (self.forced.is_none() && self.leaf_available()) {
            v.leaf = Some(self.embed_doc(Space::Leaf, text)?);
        }
        Ok(v)
    }
}

/// Non-empty string (JavaScript truthiness).
pub fn truthy(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|p| !p.is_empty())
}

fn str_arg(a: &Value, k: &str) -> Option<String> {
    a.get(k).and_then(Value::as_str).map(str::to_string)
}

fn int_arg(a: &Value, k: &str) -> Option<i64> {
    a.get(k).and_then(Value::as_i64)
}

fn wants_json(a: &Value) -> bool {
    a.get("format").and_then(Value::as_str) == Some("json")
}

fn mem_json(m: &Memory) -> Value {
    let mut via: Vec<String> = Vec::new();
    for p in m.provenance() {
        let t = p["tool"].as_str().filter(|s| !s.is_empty()).or(p["source"].as_str());
        if let Some(t) = t {
            if !via.iter().any(|x| x == t) {
                via.push(t.to_string());
            }
        }
    }
    json!({
        "id": m.id, "kind": m.kind, "text": m.text, "project": m.project,
        "seen": m.seen_count, "via": via, "last_seen": m.last_seen, "status": m.status,
    })
}

fn project_as_query(project: &str) -> String {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"[-_./]+").expect("project query"));
    crate::js::trim(&re.replace_all(project, " ")).to_string()
}

/// Close matches from OTHER projects for a thin project scope.
fn related_from_other_projects(
    brain: &Brain,
    space: Space,
    query: &str,
    qvec: &[f32],
    project: &str,
    exclude: &HashSet<i64>,
) -> Res<Vec<Memory>> {
    let min = Thresholds::for_space(space).related_min;
    let mut store = brain.reader();
    let same: HashSet<String> = store.project_variants(project)?.into_iter().collect();
    let hits = store.search(space, query, qvec, None, 30, Some(min))?;
    Ok(hits
        .into_iter()
        .filter(|h| {
            !exclude.contains(&h.mem.id)
                && !h.mem.project.as_ref().is_some_and(|p| same.contains(p))
                && h.cosine.unwrap_or(0.0) >= min
        })
        .take(8)
        .map(|h| h.mem)
        .collect())
}

pub fn memory_resume(brain: &Brain, who: &Ident, a: &Value) -> Res<String> {
    let project = str_arg(a, "project");
    let budget = int_arg(a, "tokenBudget").unwrap_or(DEFAULT_TOKEN_BUDGET);
    let space = brain.primary();
    brain.touch(who, truthy(&project));
    let ranked = rank_for_resume(brain.reader().resume_candidates(project.as_deref())?);
    let related = match truthy(&project) {
        Some(p) if ranked.len() < RESUME_MIN_SCOPED => {
            let q = project_as_query(p);
            let qvec = brain.embed_query(space, &q)?;
            let exclude: HashSet<i64> = ranked.iter().map(|m| m.id).collect();
            related_from_other_projects(brain, space, &q, &qvec, p, &exclude)?
        }
        _ => vec![],
    };
    // The tracker and live board come first, inside the same token budget
    // (at most half of it); with nothing to show the reply is v1's exactly.
    let (top, top_used) = ledger::resume_block(&mut brain.reader(), truthy(&project), who, budget / 2)?;
    let mem_budget = budget - top_used;
    let opts = LineOpts { max_chars: Some(RESUME_LINE_MAX_CHARS), show_project: false };
    let mut body = render_with_related(&ranked, &related, mem_budget, opts);
    if body.is_empty() {
        body = "No matching memories yet.".into();
    }
    let open = brain.reader().open_contradictions(project.as_deref())?;
    if wants_json(a) {
        return Ok(json!({
            "project": project, "board": top,
            "memories": ranked.iter().map(mem_json).collect::<Vec<_>>(),
            "related": related.iter().map(mem_json).collect::<Vec<_>>(),
            "contradictions": open.iter().map(|c| json!({ "now": c.active_text, "was": c.superseded_text })).collect::<Vec<_>>(),
        })
        .to_string());
    }
    let note = match open.first() {
        Some(c) => format!(
            "\n\nHeads up: {} unresolved contradiction(s) on record. Most recent: \"{}\" (now) vs \"{}\" (old).",
            open.len(),
            clip(&c.active_text, 160),
            clip(&c.superseded_text, 160)
        ),
        None => String::new(),
    };
    let header = match truthy(&project) {
        Some(p) => format!("Known memory for \"{p}\":"),
        None => "Known memory (all projects):".into(),
    };
    Ok(format!("{top}{header}\n{body}{note}"))
}

pub fn memory_search(brain: &Brain, who: &Ident, a: &Value) -> Res<String> {
    let query = str_arg(a, "query").unwrap_or_default();
    let project = str_arg(a, "project");
    let budget = int_arg(a, "tokenBudget").unwrap_or(DEFAULT_TOKEN_BUDGET);
    let space = brain.primary();
    let th = Thresholds::for_space(space);
    let t0 = std::time::Instant::now();
    let qvec = brain.embed_query(space, &query)?;
    let t_embed = t0.elapsed();
    brain.touch(who, truthy(&project));
    let hits = brain.reader().search(space, &query, &qvec, project.as_deref(), 20, Some(th.search_min))?;
    if crate::store::profiling() {
        eprintln!("[profile] memory_search embed {:.1}ms total {:.1}ms", t_embed.as_secs_f64() * 1000.0, t0.elapsed().as_secs_f64() * 1000.0);
    }
    let mems: Vec<Memory> = hits.iter().map(|h| h.mem.clone()).collect();
    let related = match truthy(&project) {
        Some(p) if mems.len() < SEARCH_MIN_SCOPED => {
            let exclude: HashSet<i64> = mems.iter().map(|m| m.id).collect();
            related_from_other_projects(brain, space, &query, &qvec, p, &exclude)?
        }
        _ => vec![],
    };
    if wants_json(a) {
        return Ok(json!({
            "query": query, "space": space.name(),
            "results": hits.iter().map(|h| { let mut v = mem_json(&h.mem); v["score"] = json!(h.score); v["cosine"] = json!(h.cosine); v }).collect::<Vec<_>>(),
            "related": related.iter().map(mem_json).collect::<Vec<_>>(),
        })
        .to_string());
    }
    let body = render_with_related(&mems, &related, budget, LineOpts::default());
    if body.is_empty() {
        return Ok(format!("No memories found for: \"{query}\"."));
    }
    Ok(format!("Memories for \"{query}\":\n{body}"))
}

/// Embed and merge candidates one by one.
pub fn ingest(brain: &Brain, ev: &Event, cands: &[Candidate], who: &Ident) -> Res<Vec<Outcome>> {
    let space = brain.primary();
    let mut out = Vec::new();
    for c in cands {
        let vecs = brain.doc_vecs(&c.text)?;
        let mut s = brain.store();
        out.push(s.merge_candidate(ev, c, &vecs, space, who)?);
    }
    Ok(out)
}

pub fn summarize(results: &[Outcome]) -> String {
    if results.is_empty() {
        return "Nothing durable to remember in that text (filtered as chit-chat).".into();
    }
    let o = LineOpts::default();
    results
        .iter()
        .map(|r| match r {
            Outcome::Inserted(m) => format!("+ remembered: {}", format_line(m, o)),
            Outcome::Deduped(m) => format!("= already knew this (merged observation): {}", format_line(m, o)),
            Outcome::Superseded { active, old } => format!(
                "! updated (superseded older): now {}\n    was: {}",
                format_line(active, o),
                old.text
            ),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// source ?? tool.toLowerCase() ?? 'manual', as the Node version derives it.
pub fn event_from(a: &Value) -> Event {
    let tool = str_arg(a, "tool");
    let source = str_arg(a, "source")
        .or_else(|| tool.as_ref().map(|t| t.to_lowercase()))
        .unwrap_or_else(|| "manual".into());
    Event { source, tool, model: str_arg(a, "model"), ts: now_ms(), project: str_arg(a, "project"), role: None }
}

pub fn memory_save(brain: &Brain, who: &Ident, a: &Value) -> Res<String> {
    let idem = str_arg(a, "idempotency_key").filter(|k| !k.is_empty());
    if let Some(k) = &idem {
        if let Some(reply) = ledger::idem_reply(&brain.store().conn, k)? {
            return Ok(reply);
        }
    }
    let text = str_arg(a, "text").unwrap_or_default();
    let kind = str_arg(a, "kind");
    let ev = event_from(a);
    let safe = redact_secrets(&text);
    let cands = note_candidates(&safe.text, kind.as_deref());
    let results = ingest(brain, &ev, &cands, who)?;
    let mut reply = summarize(&results);
    if let Some(line) = crate::items::auto_live(&mut brain.store(), who, &safe.text)? {
        reply.push('\n');
        reply.push_str(&line);
    }
    {
        let mut s = brain.store();
        ledger::touch(&s.conn, who, truthy(&ev.project))?;
        if idem.is_some() {
            ledger::log_event(&mut s, "memory.save", ev.project.as_deref(), who, idem.as_deref(), &json!({ "reply": reply }))?;
        }
    }
    if wants_json(a) {
        return Ok(json!({
            "results": results.iter().map(|r| match r {
                Outcome::Inserted(m) => json!({ "action": "inserted", "memory": mem_json(m) }),
                Outcome::Deduped(m) => json!({ "action": "deduped", "memory": mem_json(m) }),
                Outcome::Superseded { active, old } => json!({ "action": "superseded", "memory": mem_json(active), "was": old.text }),
            }).collect::<Vec<_>>(),
            "reply": reply,
        })
        .to_string());
    }
    Ok(reply)
}

/// Chat-mode ingest of one transcript turn (split into atomic candidates).
pub fn ingest_chat(brain: &Brain, ev: &Event, text: &str, kind: Option<&str>, who: &Ident) -> Res<Vec<Outcome>> {
    let safe = redact_secrets(text);
    let cands = chat_candidates(&safe.text, kind);
    ingest(brain, ev, &cands, who)
}

pub fn memory_recent(brain: &Brain, who: &Ident, a: &Value) -> Res<String> {
    let project = str_arg(a, "project");
    let limit = int_arg(a, "limit").unwrap_or(10);
    brain.touch(who, truthy(&project));
    let mems = brain.reader().recent(limit, project.as_deref())?;
    if wants_json(a) {
        return Ok(json!({ "memories": mems.iter().map(mem_json).collect::<Vec<_>>() }).to_string());
    }
    if mems.is_empty() {
        return Ok("No memories yet.".into());
    }
    Ok(mems.iter().map(|m| format_line(m, LineOpts::default())).collect::<Vec<_>>().join("\n"))
}

pub fn memory_stats(brain: &Brain, _who: &Ident, a: &Value) -> Res<String> {
    let s = brain.reader();
    let st = s.stats()?;
    let (jm, bt) = s.sqlite_info()?;
    if wants_json(a) {
        return Ok(json!({
            "db": s.db_path.display().to_string(), "total": st.total, "active": st.active,
            "superseded": st.superseded, "contradictions": st.contradictions,
            "by_kind": st.by_kind.iter().map(|(k, c)| (k.clone(), json!(c))).collect::<serde_json::Map<_, _>>(),
            "journal_mode": jm, "busy_timeout_ms": bt,
        })
        .to_string());
    }
    let by_kind = st.by_kind.iter().map(|(k, c)| format!("{k}={c}")).collect::<Vec<_>>().join(", ");
    Ok([
        format!("db: {}", s.db_path.display()),
        format!("total: {} (active {}, superseded {})", st.total, st.active, st.superseded),
        format!("contradictions: {}", st.contradictions),
        format!("by kind (active): {}", if by_kind.is_empty() { "none" } else { &by_kind }),
        format!("sqlite: journal_mode={jm}, busy_timeout={bt}ms"),
    ]
    .join("\n"))
}

/// Dispatch one validated tool call.
pub fn call(brain: &Brain, who: &Ident, name: &str, args: &Value) -> Res<String> {
    match name {
        "memory_resume" => memory_resume(brain, who, args),
        "memory_search" => memory_search(brain, who, args),
        "memory_save" => memory_save(brain, who, args),
        "memory_recent" => memory_recent(brain, who, args),
        "memory_stats" => memory_stats(brain, who, args),
        other => ledger::call(brain, who, other, args),
    }
}
