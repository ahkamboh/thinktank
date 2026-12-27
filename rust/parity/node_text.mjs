// Parity helper: run the Node edition's text functions over a list of inputs
// so `thinktank debug-text` can be compared with them exactly.
//
// usage: node node_text.mjs <repo-root> <in.json> <out.json>
// in.json: { "texts": [string], "pairs": [[a, b]], "projects": [string] }
import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const [repo, inPath, outPath] = process.argv.slice(2);
const core = await import(pathToFileURL(join(repo, 'packages/core/dist/index.js')).href);
const input = JSON.parse(readFileSync(inPath, 'utf8'));
const out = {
  texts: input.texts.map((t) => {
    const r = core.redactSecrets(t);
    return {
      redact: r.text,
      found: r.found.length,
      sentences: core.splitSentences(t),
      classify: core.classify(t),
      trivial: core.isTrivialNote(t),
      noise: core.isNoise(t),
      chunks: core.chunkNote(t, 300),
      note: core.noteCandidates({ source: 'x', ts: 0, text: t }).map((c) => [c.text, c.kind]),
    };
  }),
  pairs: input.pairs.map(([a, b]) => [core.contradicts(a, b), core.addsInformation(a, b)]),
  projects: input.projects.map((p) => core.projectKey(p)),
};
writeFileSync(outPath, JSON.stringify(out));
