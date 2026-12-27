// Parity helper: run the Node edition's own search code on a database copy
// and print ranked ids, scores and FTS rows as JSON, so the Rust edition's
// `thinktank debug-search` / `debug-fts` output can be compared line by line.
//
// usage: node node_rank.mjs <repo-root> <db-path> <queries.json> <out.json>
// queries.json: [{ "q": "...", "project": "..." | null }]
import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const [repo, dbPath, queriesPath, outPath] = process.argv.slice(2);
const core = await import(pathToFileURL(join(repo, 'packages/core/dist/index.js')).href);
const { MemoryStore } = core;
const store = new MemoryStore(dbPath);
// Reach the private connection only for the FTS-only comparison.
const db = store.db;
const queries = JSON.parse(readFileSync(queriesPath, 'utf8'));

function ftsExpr(query) {
  const STOP = new Set(['a','an','the','and','or','but','is','are','was','were','be','been','being','do','does','did','to','of','in','on','at','by','for','with','from','as','it','its','this','that','these','those','what','which','who','whom','how','why','when','where','we','you','they','he','she','our','my','your','their','should','would','could','can','will','shall','may','might','must','have','has','had','not','no','so','if','then','than','there','here','about','into','over','use','used','uses','using','me','us','any','all']);
  const all = query.toLowerCase().split(/[^\p{L}\p{N}]+/u).filter((t) => t.length > 1);
  const content = all.filter((t) => !STOP.has(t));
  const tokens = content.length > 0 ? content : all;
  if (tokens.length === 0) return null;
  return tokens.map((t) => `"${t.replace(/"/g, '')}"`).join(' OR ');
}

const out = [];
for (const { q, project } of queries) {
  const t0 = performance.now();
  const hits = await store.search(q, { project: project ?? undefined, limit: 20, minCosine: 0.25 });
  const ms = performance.now() - t0;
  const expr = ftsExpr(q);
  const fts = expr
    ? db.prepare('SELECT rowid AS id, bm25(memories_fts) AS score FROM memories_fts WHERE memories_fts MATCH ? ORDER BY score LIMIT 80').all(expr)
    : [];
  out.push({
    q,
    project,
    ms,
    hits: hits.map((h) => ({ id: h.id, score: h.score, cosine: h.cosine })),
    fts: fts.map((r) => ({ id: Number(r.id), score: r.score })),
  });
}
writeFileSync(outPath, JSON.stringify(out));
store.close();
