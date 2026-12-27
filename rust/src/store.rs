//! The shared database: same file, schema and queries as
//! packages/core/src/db.ts (memories + sqlite-vec + FTS5 + contradictions),
//! plus the merge flow from merge.ts, which runs inside one transaction.

use crate::embed::{to_blob, EMBED_DIM};
use crate::ledger::{self, Ident};
use crate::extract::Candidate;
use crate::js::{self, now_ms};
use crate::merge::{adds_information, conflictable, contradicts, topic_label};
use crate::project::{base_importance, load_aliases, project_key, recency_boost, Aliases};
use rusqlite::types::Value;
use rusqlite::{params_from_iter, Connection, OptionalExtension, Row};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// Which vector index a query or write uses.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Space {
    /// all-MiniLM-L6-v2 in `memories_vec` (what v1.0.0 reads and writes).
    MiniLm,
    /// The new model in `memories_vec2`.
    Leaf,
}

impl Space {
    pub fn table(self) -> &'static str {
        match self {
            Space::MiniLm => "memories_vec",
            Space::Leaf => "memories_vec2",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Space::MiniLm => "minilm",
            Space::Leaf => "leaf",
        }
    }
    pub fn dim(self) -> usize {
        match self {
            Space::MiniLm => EMBED_DIM,
            Space::Leaf => 768,
        }
    }
}

/// Similarity thresholds, tuned per model (cosine values differ by model).
#[derive(Clone, Copy, Debug)]
pub struct Thresholds {
    pub dedupe: f64,
    pub conflict_min: f64,
    pub search_min: f64,
    pub related_min: f64,
}

impl Thresholds {
    pub fn for_space(s: Space) -> Self {
        match s {
            // The Node version's values.
            Space::MiniLm => Thresholds { dedupe: 0.92, conflict_min: 0.4, search_min: 0.25, related_min: 0.3 },
            // mdbr-leaf-ir scores everything higher; these match MiniLM's cut-offs
            // by quantile on the real store (`thinktank tune`, rust/PARITY.md).
            Space::Leaf => Thresholds { dedupe: 0.96, conflict_min: 0.53, search_min: 0.33, related_min: 0.36 },
        }
    }
}

/// The vectors computed for one text.
#[derive(Clone, Debug, Default)]
pub struct Vecs {
    pub minilm: Option<Vec<f32>>,
    pub leaf: Option<Vec<f32>>,
}

impl Vecs {
    pub fn get(&self, s: Space) -> Option<&[f32]> {
        match s {
            Space::MiniLm => self.minilm.as_deref(),
            Space::Leaf => self.leaf.as_deref(),
        }
    }
}

/// THINKTANK_PROFILE=1 logs per-stage timings to stderr (the daemon log).
pub fn profiling() -> bool {
    use std::sync::OnceLock;
    static P: OnceLock<bool> = OnceLock::new();
    *P.get_or_init(|| std::env::var("THINKTANK_PROFILE").is_ok_and(|v| v == "1"))
}

/// Reciprocal-rank-fusion constant.
const RRF_K: f64 = 60.0;
/// How long a connection waits for another process's write lock.
pub const BUSY_TIMEOUT_MS: u64 = 5000;
/// How long the distinct-project list is cached.
const PROJECT_CACHE: Duration = Duration::from_millis(5000);

pub type Res<T> = Result<T, String>;

fn e<E: std::fmt::Display>(err: E) -> String {
    err.to_string()
}

/// One stored memory row.
#[derive(Clone, Debug)]
pub struct Memory {
    pub id: i64,
    pub source: String,
    pub tool: Option<String>,
    pub model: Option<String>,
    pub ts: i64,
    pub project: Option<String>,
    pub role: Option<String>,
    pub text: String,
    pub kind: String,
    pub status: String,
    pub seen_count: i64,
    pub importance: f64,
    pub last_seen: i64,
    pub sources: Option<String>,
    pub superseded_by: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Memory {
    /// Provenance entries, parsed like `parseSources` (anything but a JSON
    /// array reads as empty).
    pub fn provenance(&self) -> Vec<serde_json::Value> {
        match self.sources.as_deref().map(serde_json::from_str::<serde_json::Value>) {
            Some(Ok(serde_json::Value::Array(a))) => a,
            _ => vec![],
        }
    }
}

/// A search hit with its scores.
#[derive(Clone, Debug)]
pub struct Hit {
    pub mem: Memory,
    pub score: f64,
    pub distance: Option<f64>,
    pub cosine: Option<f64>,
}

const MEM_COLS: &str = "id, source, tool, model, ts, project, role, text, kind, status, seen_count, importance, last_seen, sources, superseded_by, created_at, updated_at";

fn int(row: &Row, i: usize) -> rusqlite::Result<i64> {
    Ok(match row.get_ref(i)? {
        rusqlite::types::ValueRef::Integer(v) => v,
        rusqlite::types::ValueRef::Real(v) => v as i64,
        rusqlite::types::ValueRef::Null => 0,
        _ => 0,
    })
}

fn opt_int(row: &Row, i: usize) -> rusqlite::Result<Option<i64>> {
    Ok(match row.get_ref(i)? {
        rusqlite::types::ValueRef::Null => None,
        _ => Some(int(row, i)?),
    })
}

fn row_to_memory(r: &Row) -> rusqlite::Result<Memory> {
    Ok(Memory {
        id: r.get(0)?,
        source: r.get(1)?,
        tool: r.get(2)?,
        model: r.get(3)?,
        ts: int(r, 4)?,
        project: r.get(5)?,
        role: r.get(6)?,
        text: r.get(7)?,
        kind: r.get(8)?,
        status: r.get(9)?,
        seen_count: int(r, 10)?,
        importance: r.get(11)?,
        last_seen: int(r, 12)?,
        sources: r.get(13)?,
        superseded_by: opt_int(r, 14)?,
        created_at: int(r, 15)?,
        updated_at: int(r, 16)?,
    })
}

/// sqlite-vec returns plain L2 distance; vectors are normalized, so
/// cosine = 1 - d²/2.
pub fn distance_to_cosine(d: f64) -> f64 {
    (1.0 - (d * d) / 2.0).clamp(-1.0, 1.0)
}

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(",")
}

const FTS_STOPWORDS: &[&str] = &[
    "a", "an", "the", "and", "or", "but", "is", "are", "was", "were", "be", "been", "being", "do",
    "does", "did", "to", "of", "in", "on", "at", "by", "for", "with", "from", "as", "it", "its",
    "this", "that", "these", "those", "what", "which", "who", "whom", "how", "why", "when",
    "where", "we", "you", "they", "he", "she", "our", "my", "your", "their", "should", "would",
    "could", "can", "will", "shall", "may", "might", "must", "have", "has", "had", "not", "no",
    "so", "if", "then", "than", "there", "here", "about", "into", "over", "use", "used", "uses",
    "using", "me", "us", "any", "all",
];

/// A user query as a safe FTS5 MATCH expression (OR of content tokens).
fn to_fts_query(query: &str) -> Option<String> {
    use std::sync::OnceLock;
    static SPLIT: OnceLock<regex::Regex> = OnceLock::new();
    let split = SPLIT.get_or_init(|| regex::Regex::new(r"[^\p{L}\p{N}]+").expect("fts split"));
    let lower = query.to_lowercase();
    let all: Vec<&str> = split.split(&lower).filter(|t| js::len16(t) > 1).collect();
    let content: Vec<&str> = all.iter().copied().filter(|t| !FTS_STOPWORDS.contains(t)).collect();
    let tokens = if content.is_empty() { all } else { content };
    if tokens.is_empty() {
        return None;
    }
    Some(
        tokens
            .iter()
            .map(|t| format!("\"{}\"", t.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" OR "),
    )
}

struct Scope {
    clause: String,
    params: Vec<String>,
    active_only: bool,
    projects: Option<Vec<String>>,
}

/// An event coming in to be remembered (MemoryEvent).
#[derive(Clone, Debug)]
pub struct Event {
    pub source: String,
    pub tool: Option<String>,
    pub model: Option<String>,
    pub ts: i64,
    pub project: Option<String>,
    pub role: Option<String>,
}

/// What the merge did with one candidate.
pub enum Outcome {
    Inserted(Memory),
    Deduped(Memory),
    Superseded { active: Memory, old: Memory },
}

/// A recorded contradiction (only the fields the tools show).
pub struct Contradiction {
    pub active_text: String,
    pub superseded_text: String,
}

pub struct Stats {
    pub total: i64,
    pub active: i64,
    pub superseded: i64,
    pub contradictions: i64,
    pub by_kind: Vec<(String, i64)>,
}

pub struct Store {
    pub conn: Connection,
    pub db_path: PathBuf,
    alias_path: PathBuf,
    alias_stamp: Option<SystemTime>,
    aliases: Aliases,
    project_cache: Option<(Instant, Vec<(String, i64)>)>,
    /// The daemon's shared vector index and row cache (read connections only).
    pub accel: Option<std::sync::Arc<crate::vindex::Accel>>,
}

/// Register sqlite-vec for every connection opened after this call.
fn register_vec() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: sqlite3_vec_init is the extension's documented entry point;
        // auto_extension only stores the pointer and calls it per connection.
        unsafe {
            #[allow(clippy::missing_transmute_annotations)]
            rusqlite::ffi::sqlite3_auto_extension(Some(std::mem::transmute(sqlite_vec::sqlite3_vec_init as *const ())));
        }
    });
}

impl Store {
    /// An extra read-only connection (the daemon's read pool). The schema is
    /// already in place, so it skips init and refuses writes.
    pub fn open_reader(db_path: &Path, alias_path: &Path) -> Res<Self> {
        register_vec();
        let conn = Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(e)?;
        conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS)).map_err(e)?;
        conn.set_prepared_statement_cache_capacity(64);
        let mut s = Store {
            conn,
            db_path: db_path.to_path_buf(),
            alias_path: alias_path.to_path_buf(),
            alias_stamp: None,
            aliases: Aliases::new(),
            project_cache: None,
            accel: None,
        };
        s.reload_aliases();
        Ok(s)
    }

    pub fn open(db_path: &Path, alias_path: &Path) -> Res<Self> {
        if let Some(dir) = db_path.parent() {
            std::fs::create_dir_all(dir).map_err(e)?;
        }
        register_vec();
        let conn = Connection::open(db_path).map_err(e)?;
        conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS)).map_err(e)?;
        conn.set_prepared_statement_cache_capacity(64);
        if let Err(err) = conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;") {
            eprintln!("[thinktank] could not enable WAL ({err}); continuing.");
        }
        let mut s = Store {
            conn,
            db_path: db_path.to_path_buf(),
            alias_path: alias_path.to_path_buf(),
            alias_stamp: None,
            aliases: Aliases::new(),
            project_cache: None,
            accel: None,
        };
        s.init()?;
        s.reload_aliases();
        Ok(s)
    }

    fn init(&mut self) -> Res<()> {
        self.conn
            .execute_batch(&format!(
                "
      CREATE TABLE IF NOT EXISTS memories (
        id            INTEGER PRIMARY KEY AUTOINCREMENT,
        source        TEXT NOT NULL,
        tool          TEXT,
        model         TEXT,
        ts            INTEGER NOT NULL,
        project       TEXT,
        role          TEXT,
        text          TEXT NOT NULL,
        kind          TEXT NOT NULL DEFAULT 'fact',
        status        TEXT NOT NULL DEFAULT 'active',
        seen_count    INTEGER NOT NULL DEFAULT 1,
        importance    REAL NOT NULL DEFAULT 0,
        last_seen     INTEGER NOT NULL DEFAULT 0,
        sources       TEXT,
        superseded_by INTEGER,
        created_at    INTEGER NOT NULL,
        updated_at    INTEGER NOT NULL
      );

      CREATE INDEX IF NOT EXISTS idx_memories_project ON memories(project);
      CREATE INDEX IF NOT EXISTS idx_memories_status  ON memories(status);
      CREATE INDEX IF NOT EXISTS idx_memories_updated ON memories(updated_at);

      CREATE VIRTUAL TABLE IF NOT EXISTS memories_vec USING vec0(
        embedding float[{EMBED_DIM}]
      );

      CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(text);

      CREATE TABLE IF NOT EXISTS contradictions (
        id                INTEGER PRIMARY KEY AUTOINCREMENT,
        project           TEXT,
        topic             TEXT,
        active_id         INTEGER NOT NULL,
        superseded_id     INTEGER NOT NULL,
        active_text       TEXT NOT NULL,
        superseded_text   TEXT NOT NULL,
        active_source     TEXT,
        superseded_source TEXT,
        active_ts         INTEGER,
        superseded_ts     INTEGER,
        created_at        INTEGER NOT NULL
      );
    "
            ))
            .map_err(e)?;
        self.migrate()?;
        crate::ledger::init_schema(&self.conn)?;
        Ok(())
    }

    /// Columns added after the first schema, and the last_seen backfill.
    fn migrate(&mut self) -> Res<()> {
        let mut cols = Vec::new();
        {
            let mut st = self.conn.prepare("PRAGMA table_info(memories)").map_err(e)?;
            let mut rows = st.query([]).map_err(e)?;
            while let Some(r) = rows.next().map_err(e)? {
                cols.push(r.get::<_, String>(1).map_err(e)?);
            }
        }
        let add = [
            ("last_seen", "INTEGER NOT NULL DEFAULT 0"),
            ("sources", "TEXT"),
            ("superseded_by", "INTEGER"),
        ];
        let missing: Vec<_> = add.iter().filter(|(n, _)| !cols.iter().any(|c| c == n)).collect();
        let stale = missing.is_empty()
            && self
                .conn
                .query_row(
                    "SELECT 1 FROM memories WHERE last_seen = 0 OR last_seen IS NULL LIMIT 1",
                    [],
                    |_| Ok(()),
                )
                .optional()
                .map_err(e)?
                .is_some();
        if missing.is_empty() && !stale {
            return Ok(());
        }
        self.tx(|s| {
            for (name, def) in &missing {
                s.conn
                    .execute_batch(&format!("ALTER TABLE memories ADD COLUMN {name} {def}"))
                    .map_err(e)?;
            }
            s.conn
                .execute(
                    "UPDATE memories SET last_seen = ts WHERE last_seen = 0 OR last_seen IS NULL",
                    [],
                )
                .map_err(e)?;
            Ok(())
        })
    }

    /// Run `f` in one write transaction (BEGIN IMMEDIATE takes the write lock
    /// up front, so a read-then-write can't interleave with another process).
    pub fn tx<T>(&mut self, f: impl FnOnce(&mut Self) -> Res<T>) -> Res<T> {
        self.conn.execute_batch("BEGIN IMMEDIATE").map_err(e)?;
        match f(self) {
            Ok(v) => {
                if let Err(err) = self.conn.execute_batch("COMMIT") {
                    let _ = self.conn.execute_batch("ROLLBACK");
                    return Err(e(err));
                }
                Ok(v)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    /// Re-read aliases.json when it changes (the Node version reads it once
    /// per process).
    pub fn reload_aliases(&mut self) {
        let stamp = std::fs::metadata(&self.alias_path).and_then(|m| m.modified()).ok();
        if stamp != self.alias_stamp || (stamp.is_none() && !self.aliases.is_empty()) {
            self.aliases = load_aliases(&self.alias_path);
            self.alias_stamp = stamp;
        }
    }

    pub fn sqlite_info(&self) -> Res<(String, i64)> {
        let jm: String = self
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .map_err(e)?;
        let bt: i64 = self
            .conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .map_err(e)?;
        Ok((jm, bt))
    }

    // ----- Project scoping -------------------------------------------------

    fn stored_projects(&mut self) -> Res<Vec<(String, i64)>> {
        if let Some((at, rows)) = &self.project_cache {
            if at.elapsed() < PROJECT_CACHE {
                return Ok(rows.clone());
            }
        }
        let mut st = self
            .conn
            .prepare_cached(
                "SELECT project, COUNT(*) AS c FROM memories WHERE project IS NOT NULL GROUP BY project",
            )
            .map_err(e)?;
        let rows: Vec<(String, i64)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(e)?
            .collect::<Result<_, _>>()
            .map_err(e)?;
        self.project_cache = Some((Instant::now(), rows.clone()));
        Ok(rows)
    }

    pub fn resolve_project(&self, project: &str) -> String {
        self.aliases
            .get(&project_key(project))
            .cloned()
            .unwrap_or_else(|| js::trim(project).to_string())
    }

    pub fn alias_path(&self) -> &Path {
        &self.alias_path
    }

    /// Every stored spelling of a project scope (after aliases).
    pub fn project_variants(&mut self, project: &str) -> Res<Vec<String>> {
        let resolved = self.resolve_project(project);
        let key = project_key(&resolved);
        let mut out = vec![resolved];
        for (p, _) in self.stored_projects()? {
            if project_key(&self.resolve_project(&p)) == key && !out.contains(&p) {
                out.push(p);
            }
        }
        Ok(out)
    }

    /// The name to store a new memory under.
    fn canonical_project(&mut self, project: Option<&str>) -> Res<Option<String>> {
        let Some(p) = project.filter(|p| !js::trim(p).is_empty()) else {
            return Ok(None);
        };
        let resolved = self.resolve_project(p);
        let key = project_key(&resolved);
        let mut best: Option<(String, i64)> = None;
        for (sp, c) in self.stored_projects()? {
            if project_key(&sp) != key {
                continue;
            }
            if best.as_ref().is_none_or(|b| c > b.1) {
                best = Some((sp, c));
            }
        }
        Ok(Some(best.map(|b| b.0).unwrap_or(resolved)))
    }

    fn scope(&mut self, project: Option<&str>, active_only: bool, alias: &str) -> Res<Option<Scope>> {
        let col = |c: &str| if alias.is_empty() { c.to_string() } else { format!("{alias}.{c}") };
        let mut wh = Vec::new();
        let mut params = Vec::new();
        let mut projects = None;
        if active_only {
            wh.push(format!("{} = 'active'", col("status")));
        }
        if let Some(p) = project.filter(|p| !js::trim(p).is_empty()) {
            let v = self.project_variants(p)?;
            wh.push(format!("{} IN ({})", col("project"), placeholders(v.len())));
            params.extend(v.clone());
            projects = Some(v);
        }
        Ok(if wh.is_empty() { None } else { Some(Scope { clause: wh.join(" AND "), params, active_only, projects }) })
    }

    fn knn(&mut self, space: Space, vec: &[f32], k: usize, scope: &Option<Scope>) -> Res<Vec<(i64, f64)>> {
        // Active rows (every search): the in-memory index, when it is ready.
        if let (Some(a), Some(sc)) = (&self.accel, scope) {
            if sc.active_only {
                if let Some(hits) = a.knn(space, vec, k, sc.projects.as_deref()) {
                    return Ok(hits);
                }
            }
        }
        self.knn_sqlite(space, vec, k, scope)
    }

    /// The SQL path's k nearest active rows, optionally only in these
    /// projects (the index's parity check compares with this).
    pub fn knn_sql(&mut self, space: Space, vec: &[f32], k: usize, projects: Option<&[String]>) -> Res<Vec<(i64, f64)>> {
        let mut clause = "status = 'active'".to_string();
        let mut params = Vec::new();
        if let Some(ps) = projects {
            clause.push_str(&format!(" AND project IN ({})", placeholders(ps.len())));
            params.extend(ps.iter().cloned());
        }
        let scope = Some(Scope { clause, params, active_only: true, projects: projects.map(|p| p.to_vec()) });
        self.knn_sqlite(space, vec, k, &scope)
    }

    fn knn_sqlite(&mut self, space: Space, vec: &[f32], k: usize, scope: &Option<Scope>) -> Res<Vec<(i64, f64)>> {
        let filter = scope
            .as_ref()
            .map(|s| format!("AND rowid IN (SELECT id FROM memories WHERE {})", s.clause))
            .unwrap_or_default();
        let sql = format!(
            "SELECT rowid AS id, distance
         FROM {}
         WHERE embedding MATCH ? AND k = {} {filter}
         ORDER BY distance",
            space.table(),
            k.max(1)
        );
        let mut params: Vec<Value> = vec![Value::Blob(to_blob(vec))];
        if let Some(s) = scope {
            params.extend(s.params.iter().cloned().map(Value::Text));
        }
        let mut st = self.conn.prepare_cached(&sql).map_err(e)?;
        let rows = st
            .query_map(params_from_iter(params), |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(e)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(e)?;
        Ok(rows)
    }

    /// The active memory nearest to a vector: (id, cosine).
    pub fn nearest_active(&mut self, space: Space, vec: &[f32]) -> Res<Option<(i64, f64)>> {
        let scope = Some(Scope { clause: "status = 'active'".into(), params: vec![], active_only: true, projects: None });
        Ok(self.knn(space, vec, 1, &scope)?.into_iter().next().map(|(id, d)| (id, distance_to_cosine(d))))
    }

    pub fn get_by_id(&self, id: i64) -> Res<Option<Memory>> {
        self.conn
            .query_row(&format!("SELECT {MEM_COLS} FROM memories WHERE id = ?"), [id], row_to_memory)
            .optional()
            .map_err(e)
    }

    fn by_ids(&self, ids: &[i64]) -> Res<Vec<Memory>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let (mut rows, miss) = match &self.accel {
            Some(a) => a.rows(ids),
            None => (vec![], ids.to_vec()),
        };
        if !miss.is_empty() {
            let sql = format!("SELECT {MEM_COLS} FROM memories WHERE id IN ({})", placeholders(miss.len()));
            let mut st = self.conn.prepare_cached(&sql).map_err(e)?;
            let got = st
                .query_map(params_from_iter(miss.iter()), row_to_memory)
                .map_err(e)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(e)?;
            if let Some(a) = &self.accel {
                a.keep(&got);
            }
            rows.extend(got);
        }
        // The order SQLite returns for `id IN (...)`.
        rows.sort_by_key(|m| m.id);
        Ok(rows)
    }

    /// Nearest active memories to an embedding, with cosine similarity.
    pub fn find_nearest(
        &mut self,
        space: Space,
        vec: &[f32],
        project: Option<&str>,
        limit: usize,
    ) -> Res<Vec<(Memory, f64, f64)>> {
        let limit = limit.clamp(1, 50);
        let scope = self.scope(project, true, "")?;
        let hits = self.knn(space, vec, limit, &scope)?;
        if hits.is_empty() {
            return Ok(vec![]);
        }
        let ids: Vec<i64> = hits.iter().map(|h| h.0).collect();
        let mut out: Vec<(Memory, f64, f64)> = self
            .by_ids(&ids)?
            .into_iter()
            .map(|m| {
                let d = hits.iter().find(|h| h.0 == m.id).map(|h| h.1).unwrap_or(f64::MAX);
                (m, d, distance_to_cosine(d))
            })
            .collect();
        out.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        out.truncate(limit);
        Ok(out)
    }

    /// Hybrid search: vector KNN fused with FTS5 via reciprocal rank fusion,
    /// nudged by importance and recency. `qvec` is the query's embedding.
    pub fn search(
        &mut self,
        space: Space,
        query: &str,
        qvec: &[f32],
        project: Option<&str>,
        limit: usize,
        min_cosine: Option<f64>,
    ) -> Res<Vec<Hit>> {
        let limit = limit.clamp(1, 100);
        let pool = limit * 4;
        let now = now_ms();
        let prof = profiling();
        let t0 = Instant::now();
        let scope = self.scope(project, true, "")?;
        let vec_rows = self.knn(space, qvec, pool, &scope)?;
        let t_knn = t0.elapsed();

        let mscope = self.scope(project, true, "m")?;
        let kw_rows: Vec<(i64, f64)> = match to_fts_query(query) {
            Some(expr) => {
                let (join, extra) = match &mscope {
                    Some(s) => (
                        "JOIN memories m ON m.id = memories_fts.rowid".to_string(),
                        format!("AND {}", s.clause),
                    ),
                    None => (String::new(), String::new()),
                };
                let sql = format!(
                    "SELECT memories_fts.rowid AS id, bm25(memories_fts) AS score
             FROM memories_fts
             {join}
             WHERE memories_fts MATCH ? {extra}
             ORDER BY score
             LIMIT {pool}"
                );
                let mut params = vec![expr];
                if let Some(s) = &mscope {
                    params.extend(s.params.iter().cloned());
                }
                let mut st = self.conn.prepare_cached(&sql).map_err(e)?;
                let rows = st
                    .query_map(params_from_iter(params), |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(e)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(e)?;
                rows
            }
            None => vec![],
        };

        let t_fts = t0.elapsed() - t_knn;
        // id -> (rrf, distance), in first-seen order like the JS Map.
        let mut fused: Vec<(i64, f64, Option<f64>)> = Vec::new();
        for (i, (id, d)) in vec_rows.iter().enumerate() {
            match fused.iter_mut().find(|f| f.0 == *id) {
                Some(f) => {
                    f.1 += 1.0 / (RRF_K + i as f64);
                    f.2 = Some(*d);
                }
                None => fused.push((*id, 1.0 / (RRF_K + i as f64), Some(*d))),
            }
        }
        for (i, (id, _)) in kw_rows.iter().enumerate() {
            match fused.iter_mut().find(|f| f.0 == *id) {
                Some(f) => f.1 += 1.0 / (RRF_K + i as f64),
                None => fused.push((*id, 1.0 / (RRF_K + i as f64), None)),
            }
        }
        if fused.is_empty() {
            return Ok(vec![]);
        }

        let mut missing: Vec<i64> = fused.iter().filter(|f| f.2.is_none()).map(|f| f.0).collect();
        if let Some(a) = &self.accel {
            if let Some(dists) = a.distances(space, qvec, &missing) {
                for (id, d) in dists {
                    if let Some(f) = fused.iter_mut().find(|f| f.0 == id) {
                        f.2 = Some(d);
                    }
                }
                missing.retain(|id| fused.iter().any(|f| f.0 == *id && f.2.is_none()));
            }
        }
        if !missing.is_empty() {
            let sql = format!(
                "SELECT rowid AS id, vec_distance_l2(embedding, ?) AS distance
           FROM {} WHERE rowid IN ({})",
                space.table(),
                placeholders(missing.len())
            );
            let mut params: Vec<Value> = vec![Value::Blob(to_blob(qvec))];
            params.extend(missing.iter().map(|&id| Value::Integer(id)));
            let mut st = self.conn.prepare(&sql).map_err(e)?;
            let dists = st
                .query_map(params_from_iter(params), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)))
                .map_err(e)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(e)?;
            for (id, d) in dists {
                if let Some(f) = fused.iter_mut().find(|f| f.0 == id) {
                    f.2 = Some(d);
                }
            }
        }
        let ids: Vec<i64> = fused.iter().map(|f| f.0).collect();
        let mut results = Vec::new();
        for m in self.by_ids(&ids)? {
            let f = fused.iter().find(|f| f.0 == m.id).expect("fused id");
            let cosine = f.2.map(distance_to_cosine);
            let is_kw = kw_rows.iter().any(|k| k.0 == m.id);
            if let Some(min) = min_cosine {
                if !is_kw && cosine.unwrap_or(-1.0) < min {
                    continue;
                }
            }
            let score = f.1 + 0.01 * m.importance + 0.01 * recency_boost(m.last_seen, now);
            results.push(Hit { mem: m, score, distance: f.2, cosine });
        }
        results.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        results.truncate(limit);
        if prof {
            eprintln!(
                "[profile] search knn {:.1}ms fts {:.1}ms rest {:.1}ms",
                t_knn.as_secs_f64() * 1000.0,
                t_fts.as_secs_f64() * 1000.0,
                (t0.elapsed() - t_knn - t_fts).as_secs_f64() * 1000.0
            );
        }
        Ok(results)
    }

    /// Most recently observed active memories.
    pub fn recent(&mut self, limit: i64, project: Option<&str>) -> Res<Vec<Memory>> {
        let scope = self.scope(project, true, "")?.expect("active scope");
        let sql = format!(
            "SELECT {MEM_COLS} FROM memories WHERE {}
         ORDER BY last_seen DESC, id DESC LIMIT ?",
            scope.clause
        );
        let mut params: Vec<Value> = scope.params.into_iter().map(Value::Text).collect();
        params.push(Value::Integer(limit));
        let mut st = self.conn.prepare_cached(&sql).map_err(e)?;
        let rows = st
            .query_map(params_from_iter(params), row_to_memory)
            .map_err(e)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(e)?;
        Ok(rows)
    }

    /// Resume pool: newest 30, every active constraint/preference (200),
    /// recent decisions (30); deduped, in that order.
    pub fn resume_candidates(&mut self, project: Option<&str>) -> Res<Vec<Memory>> {
        let scope = self.scope(project, true, "")?.expect("active scope");
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for (extra, limit) in [
            ("", 30i64),
            ("AND kind IN ('constraint', 'preference')", 200),
            ("AND kind = 'decision'", 30),
        ] {
            let sql = format!(
                "SELECT {MEM_COLS} FROM memories WHERE {} {extra}
           ORDER BY last_seen DESC, id DESC LIMIT ?",
                scope.clause
            );
            let mut params: Vec<Value> = scope.params.iter().cloned().map(Value::Text).collect();
            params.push(Value::Integer(limit));
            let mut st = self.conn.prepare_cached(&sql).map_err(e)?;
            let rows = st
                .query_map(params_from_iter(params), row_to_memory)
                .map_err(e)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(e)?;
            for m in rows {
                if seen.insert(m.id) {
                    out.push(m);
                }
            }
        }
        Ok(out)
    }

    pub fn stats(&self) -> Res<Stats> {
        let q = |sql: &str| -> Res<i64> { self.conn.query_row(sql, [], |r| r.get(0)).map_err(e) };
        let total = q("SELECT COUNT(*) AS c FROM memories")?;
        let active = q("SELECT COUNT(*) AS c FROM memories WHERE status = 'active'")?;
        let contradictions = q("SELECT COUNT(*) AS c FROM contradictions")?;
        let mut st = self
            .conn
            .prepare("SELECT kind, COUNT(*) AS c FROM memories WHERE status = 'active' GROUP BY kind")
            .map_err(e)?;
        let by_kind = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(e)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(e)?;
        Ok(Stats { total, active, superseded: total - active, contradictions, by_kind })
    }

    /// Contradictions still in force (winner active, loser still superseded
    /// by it) that still pass `contradicts()`, newest first.
    pub fn open_contradictions(&mut self, project: Option<&str>) -> Res<Vec<Contradiction>> {
        let mut wh = Vec::new();
        let mut params: Vec<String> = Vec::new();
        if let Some(p) = project.filter(|p| !js::trim(p).is_empty()) {
            let v = self.project_variants(p)?;
            wh.push(format!("c.project IN ({})", placeholders(v.len())));
            params.extend(v);
        }
        wh.push("EXISTS (SELECT 1 FROM memories a WHERE a.id = c.active_id AND a.status = 'active')".into());
        wh.push(
            "EXISTS (SELECT 1 FROM memories s WHERE s.id = c.superseded_id
                 AND s.status = 'superseded' AND s.superseded_by = c.active_id)"
                .into(),
        );
        let sql = format!(
            "SELECT c.active_text, c.superseded_text FROM contradictions c WHERE {} ORDER BY c.created_at DESC, c.id DESC",
            wh.join(" AND ")
        );
        let mut st = self.conn.prepare_cached(&sql).map_err(e)?;
        let rows = st
            .query_map(params_from_iter(params), |r| {
                Ok(Contradiction { active_text: r.get(0)?, superseded_text: r.get(1)? })
            })
            .map_err(e)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(e)?;
        Ok(rows
            .into_iter()
            .filter(|c| contradicts(&c.active_text, &c.superseded_text))
            .collect())
    }

    // ----- Writes ------------------------------------------------------------

    /// One provenance entry, keys in JSON.stringify's order
    /// (`{source, tool, model, ts}`); serde_json's map would sort them.
    fn prov_json(ev: &Event) -> String {
        let s = |v: &Option<String>| serde_json::to_string(v).unwrap_or_else(|_| "null".into());
        format!(
            "{{\"source\":{},\"tool\":{},\"model\":{},\"ts\":{}}}",
            serde_json::to_string(&ev.source).unwrap_or_default(),
            s(&ev.tool),
            s(&ev.model),
            ev.ts
        )
    }

    /// Insert one memory with its vector and FTS row (caller holds the
    /// transaction).
    fn insert_memory(&mut self, ev: &Event, text: &str, kind: &str, vecs: &Vecs) -> Res<Memory> {
        let now = now_ms();
        let prov = format!("[{}]", Self::prov_json(ev));
        let importance = base_importance(kind, 1);
        let project = self.canonical_project(ev.project.as_deref())?;
        self.conn
            .execute(
                "INSERT INTO memories
          (source, tool, model, ts, project, role, text, kind, status, seen_count,
           importance, last_seen, sources, superseded_by, created_at, updated_at)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'active', ?, ?, ?, ?, NULL, ?, ?)",
                rusqlite::params![
                    ev.source, ev.tool, ev.model, ev.ts, project, ev.role, text, kind, 1i64,
                    importance, ev.ts, prov, now, now
                ],
            )
            .map_err(e)?;
        let id = self.conn.last_insert_rowid();
        for space in [Space::MiniLm, Space::Leaf] {
            if let Some(v) = vecs.get(space) {
                self.conn
                    .execute(
                        &format!("INSERT INTO {}(rowid, embedding) VALUES (?, ?)", space.table()),
                        rusqlite::params![id, to_blob(v)],
                    )
                    .map_err(e)?;
            }
        }
        self.conn
            .execute("INSERT INTO memories_fts(rowid, text) VALUES (?, ?)", rusqlite::params![id, text])
            .map_err(e)?;
        if let Some(p) = &project {
            let known = self
                .project_cache
                .as_ref()
                .is_some_and(|(_, rows)| rows.iter().any(|r| &r.0 == p));
            if !known {
                self.project_cache = None;
            }
        }
        self.get_by_id(id)?.ok_or_else(|| "inserted row vanished".to_string())
    }

    /// A dedupe hit: bump seen_count, refresh last_seen, append provenance.
    fn record_observation(&mut self, id: i64, ev: &Event) -> Res<Memory> {
        let mem = self.get_by_id(id)?.ok_or(format!("recordObservation: memory {id} not found"))?;
        let prov = Self::prov_json(ev);
        // Append to the stored JSON as written (it is compact JSON written by
        // JSON.stringify), so earlier entries keep their exact bytes.
        let (sources, count) = match mem.sources.as_deref().map(serde_json::from_str::<serde_json::Value>) {
            Some(Ok(serde_json::Value::Array(a))) => {
                let raw = mem.sources.as_deref().unwrap_or("[]").trim();
                let inner = raw[1..raw.len() - 1].trim();
                let joined = if a.is_empty() || inner.is_empty() {
                    format!("[{prov}]")
                } else {
                    format!("[{inner},{prov}]")
                };
                (joined, a.len() + 1)
            }
            _ => (format!("[{prov}]"), 1),
        };
        let seen = mem.seen_count + 1;
        let last_seen = mem.last_seen.max(ev.ts);
        let importance = base_importance(&mem.kind, count as i64);
        self.conn
            .execute(
                "UPDATE memories
           SET seen_count = ?, last_seen = ?, sources = ?, importance = ?, updated_at = ?
           WHERE id = ?",
                rusqlite::params![seen, last_seen, sources, importance, now_ms(), id],
            )
            .map_err(e)?;
        self.get_by_id(id)?.ok_or_else(|| "observed row vanished".to_string())
    }

    fn supersede(&mut self, old_id: i64, new_id: i64) -> Res<()> {
        self.conn
            .execute(
                "UPDATE memories SET status = 'superseded', superseded_by = ?, updated_at = ?
         WHERE id = ?",
                rusqlite::params![new_id, now_ms(), old_id],
            )
            .map_err(e)?;
        Ok(())
    }

    fn log_contradiction(&mut self, raw_project: Option<&str>, topic: Option<String>, active: &Memory, old: &Memory) -> Res<()> {
        let project = active.project.clone().or(raw_project.map(str::to_string));
        self.conn
            .execute(
                "INSERT INTO contradictions
          (project, topic, active_id, superseded_id, active_text, superseded_text,
           active_source, superseded_source, active_ts, superseded_ts, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                rusqlite::params![
                    project, topic, active.id, old.id, active.text, old.text, active.source,
                    old.source, active.ts, old.ts, now_ms()
                ],
            )
            .map_err(e)?;
        Ok(())
    }

    /// Merge one candidate: dedupe, conflict (supersede + log) or insert, all
    /// in one transaction (with its event) so two writers saving the same
    /// thing can't both insert it.
    pub fn merge_candidate(&mut self, ev: &Event, cand: &Candidate, vecs: &Vecs, space: Space, who: &Ident) -> Res<Outcome> {
        let th = Thresholds::for_space(space);
        let vec = vecs.get(space).ok_or("no vector for the search space")?.to_vec();
        self.tx(|s| {
            let nearest = s.find_nearest(space, &vec, ev.project.as_deref(), 8)?;
            let outcome = 'decide: {
                if let Some((m, _, _)) = nearest.iter().find(|(m, _, cos)| {
                    *cos >= th.dedupe && !adds_information(&cand.text, &m.text) && !contradicts(&cand.text, &m.text)
                }) {
                    let id = m.id;
                    break 'decide Outcome::Deduped(s.record_observation(id, ev)?);
                }
                if conflictable(&cand.kind) {
                    for (existing, _, cos) in &nearest {
                        if *cos < th.conflict_min || !conflictable(&existing.kind) {
                            continue;
                        }
                        if !contradicts(&cand.text, &existing.text) {
                            continue;
                        }
                        let inserted = s.insert_memory(ev, &cand.text, &cand.kind, vecs)?;
                        let (active, old) = if inserted.ts >= existing.ts {
                            s.supersede(existing.id, inserted.id)?;
                            let old = s.get_by_id(existing.id)?.ok_or("superseded row vanished")?;
                            (inserted, old)
                        } else {
                            s.supersede(inserted.id, existing.id)?;
                            let old = s.get_by_id(inserted.id)?.ok_or("superseded row vanished")?;
                            (existing.clone(), old)
                        };
                        let topic = topic_label(&cand.text, &existing.text);
                        s.log_contradiction(ev.project.as_deref(), topic.clone(), &active, &old)?;
                        break 'decide Outcome::Superseded { active, old };
                    }
                }
                Outcome::Inserted(s.insert_memory(ev, &cand.text, &cand.kind, vecs)?)
            };
            let (kind, subject, payload) = match &outcome {
                Outcome::Inserted(m) => (
                    "memory.insert",
                    format!("m:{}", m.id),
                    serde_json::json!({ "id": m.id, "kind": m.kind, "text": m.text, "source": m.source, "tool": m.tool, "model": m.model }),
                ),
                Outcome::Deduped(m) => ("memory.observe", format!("m:{}", m.id), serde_json::json!({ "id": m.id, "seen": m.seen_count })),
                Outcome::Superseded { active, old } => (
                    "memory.supersede",
                    format!("m:{}", active.id),
                    serde_json::json!({ "active": active.id, "old": old.id, "kind": active.kind, "text": active.text }),
                ),
            };
            let project = match &outcome {
                Outcome::Inserted(m) | Outcome::Deduped(m) => m.project.clone(),
                Outcome::Superseded { active, .. } => active.project.clone(),
            };
            ledger::append(&s.conn, kind, project.as_deref(), Some(&subject), who, None, &payload)?;
            Ok(outcome)
        })
    }

    /// Memories with no vector in `space` (for the background backfill).
    pub fn missing_vectors(&self, space: Space, limit: i64) -> Res<Vec<(i64, String)>> {
        let sql = format!(
            "SELECT m.id, m.text FROM memories m WHERE NOT EXISTS (SELECT 1 FROM {}_rowids v WHERE v.rowid = m.id) ORDER BY m.id DESC LIMIT ?",
            space.table()
        );
        let mut st = self.conn.prepare_cached(&sql).map_err(e)?;
        let rows = st
            .query_map([limit], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(e)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(e)?;
        Ok(rows)
    }

    pub fn put_vector(&mut self, space: Space, id: i64, v: &[f32]) -> Res<()> {
        let sql = format!("INSERT OR REPLACE INTO {}(rowid, embedding) VALUES (?, ?)", space.table());
        self.conn.execute(&sql, rusqlite::params![id, to_blob(v)]).map(|_| ()).map_err(e)
    }

    pub fn count_vectors(&self, space: Space) -> Res<i64> {
        self.conn
            .query_row(&format!("SELECT COUNT(*) FROM {}", space.table()), [], |r| r.get(0))
            .map_err(e)
    }

    /// Stored embedding of a memory (for the self-check against the model).
    pub fn stored_vector(&self, space: Space, id: i64) -> Res<Option<Vec<f32>>> {
        self.conn
            .query_row(&format!("SELECT embedding FROM {} WHERE rowid = ?", space.table()), [id], |r| r.get::<_, Vec<u8>>(0))
            .optional()
            .map(|o| o.map(|b| crate::embed::from_blob(&b)))
            .map_err(e)
    }

    /// FTS-only ranking (parity diagnostics): the same MATCH expression and
    /// bm25 order the hybrid search uses, unscoped.
    pub fn debug_fts(&self, query: &str) -> Res<Vec<(i64, f64)>> {
        let Some(expr) = to_fts_query(query) else { return Ok(vec![]) };
        let mut st = self
            .conn
            .prepare("SELECT rowid AS id, bm25(memories_fts) AS score FROM memories_fts WHERE memories_fts MATCH ? ORDER BY score LIMIT 80")
            .map_err(e)?;
        let rows = st
            .query_map([expr], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(e)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(e)?;
        Ok(rows)
    }

    pub fn sqlite_version(&self) -> String {
        self.conn
            .query_row("SELECT sqlite_version() || ' / vec ' || vec_version()", [], |r| r.get(0))
            .unwrap_or_else(|_| "?".into())
    }
}
