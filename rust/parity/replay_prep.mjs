// Parity helper: turn a database COPY into "the store as it was N saves ago"
// and write those N saves out for replay. Removes the newest N memories (and
// their vector and FTS rows and contradictions), and makes active again any
// memory one of them had superseded. Never point this at the live database.
//
// usage: node replay_prep.mjs <repo-root> <db-copy> <n> <saves-out.json>
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const [repo, dbPath, nRaw, outPath] = process.argv.slice(2);
if (dbPath.endsWith('/.thinktank/thinktank.db')) throw new Error('refusing to touch the live database');
const { MemoryStore } = await import(pathToFileURL(join(repo, 'packages/core/dist/index.js')).href);
const store = new MemoryStore(dbPath);
const db = store.db;
const n = Number(nRaw);
const rows = db
  .prepare('SELECT id, text, kind, project, source, tool, model FROM memories ORDER BY id DESC LIMIT ?')
  .all(n)
  .reverse();
const cutoff = rows[0].id;
db.exec('BEGIN IMMEDIATE');
db.prepare("UPDATE memories SET status = 'active', superseded_by = NULL WHERE superseded_by >= ?").run(cutoff);
db.prepare('DELETE FROM contradictions WHERE active_id >= ? OR superseded_id >= ?').run(cutoff, cutoff);
const hasVec2 = db.prepare("SELECT 1 FROM sqlite_master WHERE name = 'memories_vec2'").get() !== undefined;
for (const r of rows) {
  db.prepare('DELETE FROM memories_vec WHERE rowid = ?').run(BigInt(r.id));
  if (hasVec2) db.prepare('DELETE FROM memories_vec2 WHERE rowid = ?').run(BigInt(r.id));
  db.prepare('DELETE FROM memories_fts WHERE rowid = ?').run(BigInt(r.id));
}
db.prepare('DELETE FROM memories WHERE id >= ?').run(cutoff);
db.exec('COMMIT');
writeFileSync(outPath, JSON.stringify(rows));
store.close();
console.log(JSON.stringify({ removed: rows.length, cutoff }));
