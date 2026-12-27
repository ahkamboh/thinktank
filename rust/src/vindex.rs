//! The daemon's search accelerator: an in-memory vector index plus a hot-row
//! cache, shared by its read connections.
//!
//! The index holds the active memories' vectors for a model, 4 rows to a
//! block and dimension-major inside a block, and scores the 4 rows at once
//! with SIMD (one row per lane). Each row's distance is summed in exactly
//! the order and rounding sqlite-vec's build uses (its NEON loop: 16 partial
//! sums with fused multiply-add, then a fixed tree of adds), so distances,
//! and so results, are bit-identical to the SQL path. A self-check at build
//! time compares with `vec_distance_l2` and leaves the index off if no
//! known arithmetic matches.
//!
//! It stays in step with every writer (the Node edition too) through
//! `PRAGMA data_version`: when that changes it reads only new and updated
//! rows, and rebuilds if rows were deleted. The row cache is cleared on the
//! same signal. `THINKTANK_INDEX=0` turns it all off.

use crate::store::{Memory, Res, Space, Store};
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

const LANES: usize = 4;
/// Rows kept in the hot-row cache (a search reads about 40 to 100).
const ROW_CAP: usize = 512;
/// Pending rows (active, no vector yet) retried per sync.
const PENDING_RETRY: usize = 256;

fn e<E: std::fmt::Display>(err: E) -> String {
    err.to_string()
}

fn data_version(s: &Store) -> Res<i64> {
    s.conn.query_row("PRAGMA data_version", [], |r| r.get(0)).map_err(e)
}

/// Changes whenever the memories table does (an insert raises the max id,
/// every update bumps updated_at, a delete lowers the count), but not when
/// another table is written, such as session presence on every tool call.
/// Cheap with idx_memories_updated.
fn fingerprint(s: &Store) -> Res<(i64, i64, i64, i64)> {
    s.conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM memories), (SELECT COALESCE(MAX(id), 0) FROM memories), m.u,
                    (SELECT COUNT(*) FROM memories WHERE updated_at = m.u)
             FROM (SELECT COALESCE(MAX(updated_at), 0) AS u FROM memories) m",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .map_err(e)
}

/// How sqlite-vec's build sums an L2 distance.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Arith {
    /// Its NEON loop: 16 partial sums with fused multiply-add, a fixed add tree.
    #[default]
    Neon16,
    /// Its scalar loop, with fused multiply-add.
    SeqFused,
    /// Its scalar loop, plain multiply then add.
    SeqPlain,
}

/// One model's vectors.
#[derive(Default)]
struct Data {
    dim: usize,
    arith: Arith,
    blocks: Vec<f32>,
    ids: Vec<i64>,
    /// sqlite-vec's (chunk, offset) for each row: it breaks distance ties by them.
    pos: Vec<(i64, i64)>,
    live: Vec<bool>,
    proj: Vec<u32>,
    slot_of: HashMap<i64, usize>,
    proj_ix: HashMap<Option<String>, u32>,
    pending: HashSet<i64>,
    data_version: i64,
    known: i64,
    max_id: i64,
    max_updated: i64,
    dead: usize,
}

impl Data {
    fn proj_index(&mut self, p: Option<String>) -> u32 {
        let n = self.proj_ix.len() as u32;
        *self.proj_ix.entry(p).or_insert(n)
    }

    fn add(&mut self, id: i64, v: &[f32], project: Option<String>, pos: (i64, i64)) {
        if v.len() != self.dim {
            return;
        }
        let slot = self.ids.len();
        if slot % LANES == 0 {
            self.blocks.resize(self.blocks.len() + self.dim * LANES, 0.0);
        }
        let (b, lane) = (slot / LANES, slot % LANES);
        let base = b * self.dim * LANES;
        for (d, x) in v.iter().enumerate() {
            self.blocks[base + d * LANES + lane] = *x;
        }
        let p = self.proj_index(project);
        self.ids.push(id);
        self.pos.push(pos);
        self.live.push(true);
        self.proj.push(p);
        self.slot_of.insert(id, slot);
    }

    fn row(&self, slot: usize) -> Vec<f32> {
        let (b, lane) = (slot / LANES, slot % LANES);
        let base = b * self.dim * LANES;
        (0..self.dim).map(|d| self.blocks[base + d * LANES + lane]).collect()
    }

    /// Drop dead slots once they are a third of the index.
    fn compact(&mut self) {
        if self.dead * 3 < self.ids.len() || self.ids.len() < 1024 {
            return;
        }
        let rows: Vec<(i64, Vec<f32>, u32, (i64, i64))> =
            (0..self.ids.len()).filter(|&s| self.live[s]).map(|s| (self.ids[s], self.row(s), self.proj[s], self.pos[s])).collect();
        let names: HashMap<u32, Option<String>> = self.proj_ix.iter().map(|(k, v)| (*v, k.clone())).collect();
        self.blocks.clear();
        self.ids.clear();
        self.pos.clear();
        self.live.clear();
        self.proj.clear();
        self.slot_of.clear();
        self.dead = 0;
        for (id, v, p, pos) in rows {
            let name = names.get(&p).cloned().flatten();
            self.add(id, &v, name, pos);
        }
    }
}

/// One row's L2 distance with the given arithmetic.
fn l2_row(row: &[f32], q: &[f32], arith: Arith) -> f32 {
    match arith {
        Arith::Neon16 => {
            let main = q.len() & !15;
            let mut acc = [0f32; 16];
            for c in (0..main).step_by(16) {
                for j in 0..16 {
                    let t = row[c + j] - q[c + j];
                    acc[j] = t.mul_add(t, acc[j]);
                }
            }
            let w: [f32; 4] = std::array::from_fn(|i| (acc[i] + acc[4 + i]) + (acc[8 + i] + acc[12 + i]));
            let mut sum = (w[0] + w[1]) + (w[2] + w[3]);
            for d in main..q.len() {
                let t = row[d] - q[d];
                sum = t.mul_add(t, sum);
            }
            sum.sqrt()
        }
        Arith::SeqFused | Arith::SeqPlain => {
            let mut r = 0f32;
            for (a, b) in row.iter().zip(q) {
                let t = a - b;
                r = if arith == Arith::SeqFused { t.mul_add(t, r) } else { r + t * t };
            }
            r.sqrt()
        }
    }
}

/// Distances for the 4 rows of one block (dimension-major: blk[d * 4 + row]).
#[inline]
fn score_block(blk: &[f32], q: &[f32], arith: Arith, out: &mut [f32; LANES]) {
    #[cfg(target_arch = "aarch64")]
    if arith == Arith::Neon16 {
        assert!(blk.len() >= q.len() * LANES);
        // SAFETY: the assert above keeps every load inside blk, NEON is
        // always present on aarch64, and the store writes exactly out's 4 floats.
        unsafe {
            use std::arch::aarch64::*;
            let p = blk.as_ptr();
            let main = q.len() & !15;
            let mut acc = [vdupq_n_f32(0.0); 16];
            let mut c = 0;
            while c < main {
                for (j, a) in acc.iter_mut().enumerate() {
                    let d = c + j;
                    let t = vsubq_f32(vld1q_f32(p.add(d * LANES)), vdupq_n_f32(*q.get_unchecked(d)));
                    *a = vfmaq_f32(*a, t, t);
                }
                c += 16;
            }
            let w0 = vaddq_f32(vaddq_f32(acc[0], acc[4]), vaddq_f32(acc[8], acc[12]));
            let w1 = vaddq_f32(vaddq_f32(acc[1], acc[5]), vaddq_f32(acc[9], acc[13]));
            let w2 = vaddq_f32(vaddq_f32(acc[2], acc[6]), vaddq_f32(acc[10], acc[14]));
            let w3 = vaddq_f32(vaddq_f32(acc[3], acc[7]), vaddq_f32(acc[11], acc[15]));
            let mut sum = vaddq_f32(vaddq_f32(w0, w1), vaddq_f32(w2, w3));
            for d in main..q.len() {
                let t = vsubq_f32(vld1q_f32(p.add(d * LANES)), vdupq_n_f32(*q.get_unchecked(d)));
                sum = vfmaq_f32(sum, t, t);
            }
            vst1q_f32(out.as_mut_ptr(), vsqrtq_f32(sum));
        }
        return;
    }
    for (l, o) in out.iter_mut().enumerate() {
        let row: Vec<f32> = (0..q.len()).map(|d| blk[d * LANES + l]).collect();
        *o = l2_row(&row, q, arith);
    }
}

/// (distance, chunk, offset, id), ordered like sqlite-vec's KNN: nearest
/// first; on a tie, the earlier chunk, then the later offset in a chunk.
#[derive(PartialEq)]
struct Cand(f32, i64, i64, i64);
impl Eq for Cand {}
impl PartialOrd for Cand {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Cand {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&o.0).then(self.1.cmp(&o.1)).then(o.2.cmp(&self.2))
    }
}

/// A row's vector and its (chunk, offset) in sqlite-vec.
fn read_vec(s: &Store, space: Space, id: i64) -> Option<(Vec<f32>, (i64, i64))> {
    let v = s
        .conn
        .query_row(&format!("SELECT embedding FROM {} WHERE rowid = ?", space.table()), [id], |r| r.get::<_, Vec<u8>>(0))
        .ok()
        .map(|b| crate::embed::from_blob(&b))?;
    let pos = s
        .conn
        .query_row(&format!("SELECT chunk_id, chunk_offset FROM {}_rowids WHERE rowid = ?", space.table()), [id], |r| Ok((r.get(0)?, r.get(1)?)))
        .ok()?;
    Some((v, pos))
}

/// Build one model's index from the database.
fn build(s: &Store, space: Space) -> Res<Data> {
    let mut d = Data { dim: space.dim(), ..Default::default() };
    d.data_version = data_version(s)?;
    let mut active: HashMap<i64, Option<String>> = HashMap::new();
    {
        let mut st = s.conn.prepare("SELECT id, status, project, updated_at FROM memories").map_err(e)?;
        let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<i64>>(3)?))).map_err(e)?;
        for row in rows {
            let (id, status, project, updated) = row.map_err(e)?;
            d.known += 1;
            d.max_id = d.max_id.max(id);
            d.max_updated = d.max_updated.max(updated.unwrap_or(0));
            if status == "active" {
                active.insert(id, project);
            }
        }
    }
    // Size the vector buffer once, so building never holds two copies.
    d.blocks.reserve_exact(active.len().div_ceil(LANES) * LANES * d.dim);
    if load_chunks(s, space, &active, &mut d).is_err() {
        // The chunk tables didn't look as expected: read row by row.
        d.blocks.clear();
        d.ids.clear();
        d.pos.clear();
        d.live.clear();
        d.proj.clear();
        d.slot_of.clear();
        load_rows(s, space, &active, &mut d)?;
    }
    d.pending = active.keys().filter(|id| !d.slot_of.contains_key(id)).copied().collect();
    d.arith = calibrate(s, &d)?;
    Ok(d)
}

/// Fast load: sqlite-vec's chunk tables, about one blob per 1,024 vectors.
fn load_chunks(s: &Store, space: Space, active: &HashMap<i64, Option<String>>, d: &mut Data) -> Res<()> {
    let t = space.table();
    let mut st = s
        .conn
        .prepare(&format!("SELECT c.chunk_id, c.size, c.validity, c.rowids, v.vectors FROM {t}_chunks c JOIN {t}_vector_chunks00 v ON v.rowid = c.chunk_id ORDER BY c.chunk_id"))
        .map_err(e)?;
    let mut rows = st.query([]).map_err(e)?;
    while let Some(r) = rows.next().map_err(e)? {
        let chunk: i64 = r.get(0).map_err(e)?;
        let size: i64 = r.get(1).map_err(e)?;
        let validity: Vec<u8> = r.get(2).map_err(e)?;
        let rowids: Vec<u8> = r.get(3).map_err(e)?;
        let vectors: Vec<u8> = r.get(4).map_err(e)?;
        let n = size as usize;
        if validity.len() * 8 < n || rowids.len() < n * 8 || vectors.len() < n * d.dim * 4 {
            return Err("unexpected chunk layout".into());
        }
        for i in 0..n {
            if (validity[i / 8] >> (i % 8)) & 1 == 0 {
                continue;
            }
            let id = i64::from_le_bytes(rowids[i * 8..i * 8 + 8].try_into().map_err(e)?);
            let Some(project) = active.get(&id) else { continue };
            let off = i * d.dim * 4;
            let v = crate::embed::from_blob(&vectors[off..off + d.dim * 4]);
            d.add(id, &v, project.clone(), (chunk, i as i64));
        }
    }
    Ok(())
}

/// Slow load: every vector through the virtual table, positions from `_rowids`.
fn load_rows(s: &Store, space: Space, active: &HashMap<i64, Option<String>>, d: &mut Data) -> Res<()> {
    let mut pos: HashMap<i64, (i64, i64)> = HashMap::new();
    {
        let mut st = s.conn.prepare(&format!("SELECT rowid, chunk_id, chunk_offset FROM {}_rowids", space.table())).map_err(e)?;
        let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))).map_err(e)?;
        for row in rows {
            let (id, c, o) = row.map_err(e)?;
            pos.insert(id, (c, o));
        }
    }
    {
        let mut st = s.conn.prepare(&format!("SELECT rowid, embedding FROM {}", space.table())).map_err(e)?;
        let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))).map_err(e)?;
        let mut order: Vec<(i64, Vec<f32>)> = Vec::new();
        for row in rows {
            let (id, blob) = row.map_err(e)?;
            if active.contains_key(&id) {
                order.push((id, crate::embed::from_blob(&blob)));
            }
        }
        order.sort_by_key(|x| x.0);
        for (id, v) in order {
            let Some(&ps) = pos.get(&id) else { continue };
            let p = active.get(&id).cloned().flatten();
            d.add(id, &v, p, ps);
        }
    }
    Ok(())
}

/// Which arithmetic sqlite-vec's build uses, checked against
/// `vec_distance_l2` on stored rows. Errors if none matches every pair.
fn calibrate(s: &Store, d: &Data) -> Res<Arith> {
    let n = d.ids.len().min(64);
    if n < 2 {
        return Ok(Arith::Neon16);
    }
    let mut ok = [true; 3];
    let all = [Arith::Neon16, Arith::SeqFused, Arith::SeqPlain];
    let mut sample = String::new();
    for i in 0..n {
        let a = d.row(i);
        let b = d.row((i * 7 + 1) % n);
        let sql: f64 = s
            .conn
            .query_row("SELECT vec_distance_l2(?, ?)", rusqlite::params![crate::embed::to_blob(&a), crate::embed::to_blob(&b)], |r| r.get(0))
            .map_err(e)?;
        for (k, ar) in all.iter().enumerate() {
            let v = l2_row(&a, &b, *ar) as f64;
            if v != sql {
                ok[k] = false;
                if sample.is_empty() {
                    sample = format!("sql {sql:.10}, {ar:?} {v:.10}");
                }
            }
        }
    }
    all.iter().zip(ok).find(|(_, good)| *good).map(|(a, _)| *a).ok_or_else(|| format!("vector index off: its distances don't match sqlite-vec's ({sample})"))
}

/// Bring one model's index up to the database's current state.
fn sync(d: &mut Data, s: &Store, space: Space, dv: i64) -> Res<bool> {
    let (count, max_id): (i64, i64) = s.conn.query_row("SELECT COUNT(*), COALESCE(MAX(id), 0) FROM memories", [], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?;
    let mut st = s
        .conn
        .prepare_cached(
            "SELECT id, status, project, updated_at FROM memories WHERE id > ?1
             UNION ALL SELECT id, status, project, updated_at FROM memories WHERE updated_at >= ?2 AND id <= ?1",
        )
        .map_err(e)?;
    let changed: Vec<(i64, String, Option<String>, Option<i64>)> = st
        .query_map(rusqlite::params![d.max_id, d.max_updated], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(e)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?;
    let new_rows = changed.iter().filter(|c| c.0 > d.max_id).count() as i64;
    if count != d.known + new_rows {
        // Rows were deleted: rebuild.
        return Ok(false);
    }
    for (id, status, project, updated) in changed {
        let active = status == "active";
        d.max_updated = d.max_updated.max(updated.unwrap_or(0));
        match d.slot_of.get(&id).copied() {
            Some(slot) => {
                if d.live[slot] && !active {
                    d.live[slot] = false;
                    d.dead += 1;
                } else if !d.live[slot] && active {
                    d.live[slot] = true;
                    d.dead -= 1;
                }
                d.proj[slot] = d.proj_index(project);
            }
            None if active => match read_vec(s, space, id) {
                Some((v, pos)) => {
                    d.pending.remove(&id);
                    d.add(id, &v, project, pos);
                }
                None => {
                    d.pending.insert(id);
                }
            },
            None => {
                d.pending.remove(&id);
            }
        }
    }
    // Rows that got their vector later (backfill).
    let retry: Vec<i64> = d.pending.iter().take(PENDING_RETRY).copied().collect();
    for id in retry {
        if let Some((v, pos)) = read_vec(s, space, id) {
            let row: Option<Option<String>> = s.conn.query_row("SELECT project FROM memories WHERE id = ? AND status = 'active'", [id], |r| r.get(0)).ok();
            if let Some(project) = row {
                d.add(id, &v, project, pos);
            }
            d.pending.remove(&id);
        }
    }
    d.known = count;
    d.max_id = d.max_id.max(max_id);
    d.data_version = dv;
    d.compact();
    Ok(true)
}

#[derive(Default)]
struct Slot {
    data: RwLock<Option<Data>>,
    building: AtomicBool,
    failed: AtomicBool,
}

/// LRU of memory rows.
#[derive(Default)]
struct Rows {
    map: HashMap<i64, Memory>,
    order: VecDeque<i64>,
    version: u64,
}

/// Shared by the daemon's read connections.
pub struct Accel {
    db: PathBuf,
    aliases: PathBuf,
    on: bool,
    /// The connection that watches data_version and runs syncs.
    watch: Mutex<Option<Store>>,
    spaces: [Slot; 2],
    rows: Mutex<Rows>,
    seen: AtomicI64,
    started: std::time::Instant,
    /// The memories fingerprint at the last check, and a counter bumped each
    /// time it changed (the row cache is valid while the counter stands).
    fp: Mutex<Option<(i64, i64, i64, i64)>>,
    mem_version: std::sync::atomic::AtomicU64,
}

/// No index build in the first moments after a start (the first search goes first).
const WARM_AFTER: std::time::Duration = std::time::Duration::from_millis(1500);

fn slot_ix(space: Space) -> usize {
    match space {
        Space::MiniLm => 0,
        Space::Leaf => 1,
    }
}

impl Accel {
    pub fn new(db: PathBuf, aliases: PathBuf) -> Arc<Accel> {
        let on = std::env::var("THINKTANK_INDEX").ok().as_deref() != Some("0");
        Arc::new(Accel {
            db,
            aliases,
            on,
            watch: Mutex::new(None),
            spaces: [Slot::default(), Slot::default()],
            rows: Mutex::new(Rows::default()),
            seen: AtomicI64::new(i64::MIN),
            started: std::time::Instant::now(),
            fp: Mutex::new(None),
            mem_version: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Open the watch connection and take the first fingerprint now, so the
    /// first search after a start doesn't pay for it.
    pub fn prepare(&self) {
        if self.on {
            let _ = self.fresh();
        }
    }

    /// Build a model's index in the background (the daemon calls this at start).
    pub fn warm(self: &Arc<Self>, space: Space) {
        if !self.on || self.spaces[slot_ix(space)].building.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = self.clone();
        std::thread::spawn(move || {
            let t0 = std::time::Instant::now();
            let r = Store::open_reader(&me.db, &me.aliases).and_then(|s| build(&s, space));
            match r {
                Ok(d) => {
                    eprintln!(
                        "[thinktank] {} index ready: {} rows, {:.1} MB, {:?} arithmetic, {}ms",
                        space.name(),
                        d.ids.len(),
                        (d.blocks.len() * 4) as f64 / 1e6,
                        d.arith,
                        t0.elapsed().as_millis()
                    );
                    *me.spaces[slot_ix(space)].data.write().unwrap_or_else(|p| p.into_inner()) = Some(d);
                }
                Err(err) => {
                    eprintln!("[thinktank] {} index not built: {err}", space.name());
                    me.spaces[slot_ix(space)].failed.store(true, Ordering::SeqCst);
                }
            }
        });
    }

    /// Catch up with other writers. Cheap when nothing changed.
    fn fresh(&self) -> Option<i64> {
        let mut w = self.watch.lock().unwrap_or_else(|p| p.into_inner());
        if w.is_none() {
            *w = Store::open_reader(&self.db, &self.aliases).ok();
        }
        let s = w.as_ref()?;
        let dv = data_version(s).ok()?;
        if dv == self.seen.load(Ordering::SeqCst) {
            return Some(dv);
        }
        let t0 = std::time::Instant::now();
        // Another table changed (presence, events): the memories are as they were.
        let fp = fingerprint(s).ok();
        let mut last = self.fp.lock().unwrap_or_else(|p| p.into_inner());
        if fp.is_some() && fp == *last {
            for slot in &self.spaces {
                if let Some(d) = slot.data.write().unwrap_or_else(|p| p.into_inner()).as_mut() {
                    d.data_version = dv;
                }
            }
            self.seen.store(dv, Ordering::SeqCst);
            return Some(dv);
        }
        *last = fp;
        self.mem_version.fetch_add(1, Ordering::SeqCst);
        for (i, slot) in self.spaces.iter().enumerate() {
            let space = if i == 0 { Space::MiniLm } else { Space::Leaf };
            let mut g = slot.data.write().unwrap_or_else(|p| p.into_inner());
            let Some(d) = g.as_mut() else { continue };
            if d.data_version == dv {
                continue;
            }
            match sync(d, s, space, dv) {
                Ok(true) => {}
                Ok(false) => match build(s, space) {
                    Ok(nd) => *d = nd,
                    Err(_) => *g = None,
                },
                Err(_) => *g = None,
            }
        }
        self.seen.store(dv, Ordering::SeqCst);
        if crate::store::profiling() {
            eprintln!("[profile] index sync {:.2}ms", t0.elapsed().as_secs_f64() * 1000.0);
        }
        Some(dv)
    }

    /// The `k` nearest active rows (optionally only in these projects), as
    /// (id, L2 distance) nearest first. None when the index isn't ready.
    pub fn knn(self: &Arc<Self>, space: Space, q: &[f32], k: usize, projects: Option<&[String]>) -> Option<Vec<(i64, f64)>> {
        if !self.on {
            return None;
        }
        let slot = &self.spaces[slot_ix(space)];
        if slot.failed.load(Ordering::SeqCst) {
            return None;
        }
        if slot.data.read().unwrap_or_else(|p| p.into_inner()).is_none() {
            if self.started.elapsed() >= WARM_AFTER {
                self.warm(space);
            }
            return None;
        }
        self.fresh()?;
        let g = slot.data.read().unwrap_or_else(|p| p.into_inner());
        let d = g.as_ref()?;
        if q.len() != d.dim {
            return None;
        }
        let allowed: Option<Vec<bool>> = projects.map(|ps| {
            let mut a = vec![false; d.proj_ix.len()];
            for p in ps {
                if let Some(&i) = d.proj_ix.get(&Some(p.clone())) {
                    a[i as usize] = true;
                }
            }
            a
        });
        let k = k.max(1);
        let mut heap: BinaryHeap<Cand> = BinaryHeap::with_capacity(k + 1);
        let mut out = [0f32; LANES];
        let stride = d.dim * LANES;
        for b in 0..d.ids.len().div_ceil(LANES) {
            let lo = b * LANES;
            let hi = (lo + LANES).min(d.ids.len());
            let ok = |s: usize| d.live[s] && allowed.as_ref().is_none_or(|a| a[d.proj[s] as usize]);
            if !(lo..hi).any(ok) {
                continue;
            }
            score_block(&d.blocks[b * stride..(b + 1) * stride], q, d.arith, &mut out);
            for s in lo..hi {
                if !ok(s) {
                    continue;
                }
                let c = Cand(out[s - lo], d.pos[s].0, d.pos[s].1, d.ids[s]);
                if heap.len() < k {
                    heap.push(c);
                } else if heap.peek().is_some_and(|top| c < *top) {
                    heap.pop();
                    heap.push(c);
                }
            }
        }
        let mut v = heap.into_vec();
        v.sort();
        Some(v.into_iter().map(|c| (c.3, c.0 as f64)).collect())
    }

    /// L2 distances for rows by id (keyword hits without a vector rank).
    /// None when the index isn't ready; rows it doesn't hold are left out.
    pub fn distances(&self, space: Space, q: &[f32], ids: &[i64]) -> Option<Vec<(i64, f64)>> {
        if !self.on {
            return None;
        }
        let g = self.spaces[slot_ix(space)].data.read().unwrap_or_else(|p| p.into_inner());
        let d = g.as_ref()?;
        if q.len() != d.dim || d.data_version != self.seen.load(Ordering::SeqCst) {
            return None;
        }
        Some(
            ids.iter()
                .filter_map(|id| d.slot_of.get(id).copied().filter(|&s| d.live[s]).map(|s| (*id, l2_row(&d.row(s), q, d.arith) as f64)))
                .collect(),
        )
    }

    /// Cached rows for these ids, and the ids that weren't cached.
    pub fn rows(&self, ids: &[i64]) -> (Vec<Memory>, Vec<i64>) {
        if !self.on {
            return (vec![], ids.to_vec());
        }
        if self.fresh().is_none() {
            return (vec![], ids.to_vec());
        }
        let v = self.mem_version.load(Ordering::SeqCst);
        let mut r = self.rows.lock().unwrap_or_else(|p| p.into_inner());
        if r.version != v {
            r.map.clear();
            r.order.clear();
            r.version = v;
        }
        let mut hit = Vec::new();
        let mut miss = Vec::new();
        for id in ids {
            match r.map.get(id) {
                Some(m) => hit.push(m.clone()),
                None => miss.push(*id),
            }
        }
        (hit, miss)
    }

    /// Remember rows just read (only if nothing changed since `rows`).
    pub fn keep(&self, rows: &[Memory]) {
        if !self.on {
            return;
        }
        let v = self.mem_version.load(Ordering::SeqCst);
        let mut r = self.rows.lock().unwrap_or_else(|p| p.into_inner());
        if r.version != v {
            return;
        }
        for m in rows {
            if r.map.len() >= ROW_CAP {
                if let Some(old) = r.order.pop_front() {
                    r.map.remove(&old);
                }
            }
            if r.map.insert(m.id, m.clone()).is_none() {
                r.order.push_back(m.id);
            }
        }
    }

    /// Rows and MB per model, for `status`.
    pub fn stats(&self) -> serde_json::Value {
        let one = |i: usize| {
            let g = self.spaces[i].data.read().unwrap_or_else(|p| p.into_inner());
            g.as_ref().map(|d| serde_json::json!({ "rows": d.ids.len() - d.dead, "mb": ((d.blocks.len() * 4) as f64 / 1e5).round() / 10.0 }))
        };
        serde_json::json!({ "on": self.on, "minilm": one(0), "leaf": one(1), "row_cache": self.rows.lock().map(|r| r.map.len()).unwrap_or(0) })
    }
}

/// Compare the index with sqlite-vec on a database (the parity check):
/// for each query vector, the k nearest active rows, globally and per project.
pub fn self_check(s: &mut Store, space: Space, queries: &[Vec<f32>], k: usize, projects: &[Vec<String>]) -> Res<serde_json::Value> {
    let d = build(s, space)?;
    let accel = Accel::new(s.db_path.clone(), PathBuf::new());
    *accel.spaces[slot_ix(space)].data.write().unwrap_or_else(|p| p.into_inner()) = Some(d);
    accel.seen.store(data_version(s)?, Ordering::SeqCst);
    *accel.watch.lock().unwrap_or_else(|p| p.into_inner()) = Store::open_reader(&s.db_path, &PathBuf::new()).ok();
    let (mut same, mut total, mut first_diff) = (0usize, 0usize, None);
    for (qi, q) in queries.iter().enumerate() {
        for scope in std::iter::once(None).chain(projects.iter().map(Some)) {
            let ix = accel.knn(space, q, k, scope.map(|p| p.as_slice())).unwrap_or_default();
            let sql = s.knn_sql(space, q, k, scope.map(|p| p.as_slice()))?;
            total += 1;
            if ix == sql {
                same += 1;
            } else if first_diff.is_none() {
                let at = ix.iter().zip(&sql).position(|(a, b)| a != b).unwrap_or(ix.len().min(sql.len()));
                let lo = at.saturating_sub(1);
                first_diff = Some(serde_json::json!({
                    "query": qi, "scoped": scope.is_some(), "len_index": ix.len(), "len_sql": sql.len(), "at": at,
                    "index": ix.iter().skip(lo).take(4).collect::<Vec<_>>(), "sql": sql.iter().skip(lo).take(4).collect::<Vec<_>>(),
                }));
            }
        }
    }
    Ok(serde_json::json!({ "space": space.name(), "k": k, "checks": total, "identical": same, "first_diff": first_diff }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rnd(seed: &mut u64) -> f32 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        ((*seed % 20_001) as f32 / 10_000.0) - 1.0
    }

    #[test]
    fn block_scores_match_the_row_arithmetic_bit_for_bit() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for dim in [384usize, 768, 40] {
            let rows: Vec<Vec<f32>> = (0..LANES).map(|_| (0..dim).map(|_| rnd(&mut seed)).collect()).collect();
            let q: Vec<f32> = (0..dim).map(|_| rnd(&mut seed)).collect();
            let mut blk = vec![0f32; dim * LANES];
            for (l, r) in rows.iter().enumerate() {
                for d in 0..dim {
                    blk[d * LANES + l] = r[d];
                }
            }
            for arith in [Arith::Neon16, Arith::SeqFused, Arith::SeqPlain] {
                let mut out = [0f32; LANES];
                score_block(&blk, &q, arith, &mut out);
                for (l, r) in rows.iter().enumerate() {
                    assert_eq!(out[l].to_bits(), l2_row(r, &q, arith).to_bits(), "dim {dim} {arith:?} lane {l}");
                }
            }
        }
    }

    #[test]
    fn ties_break_like_sqlite_vec() {
        // Same distance: the earlier chunk first, then the later offset in a chunk.
        let mut v = [Cand(1.0, 15, 179, 13500), Cand(1.0, 15, 348, 13669), Cand(1.0, 3, 5, 99999), Cand(0.5, 20, 0, 7)];
        v.sort();
        assert_eq!(v.iter().map(|c| c.3).collect::<Vec<_>>(), vec![7, 99999, 13669, 13500]);
    }
}
