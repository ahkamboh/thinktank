// Reference embeddings for the new model straight from its official ONNX
// graph (sentence_embedding output: mean pooling + Dense + normalize), using
// the repo's own onnxruntime-node and transformers.js tokenizer.
//
// usage: node node_leaf_ref.mjs <repo-root> <model-dir> <texts.json> <out.json> [--query]
import { readFileSync, writeFileSync } from 'node:fs';
import { join, dirname, basename } from 'node:path';
import { pathToFileURL } from 'node:url';
import { createRequire } from 'node:module';

const [repo, modelDir, inPath, outPath] = process.argv.slice(2);
const query = process.argv.includes('--query');
const tjsDir = join(repo, 'node_modules/.pnpm/@huggingface+transformers@3.8.1/node_modules/@huggingface/transformers');
const { AutoTokenizer, env } = await import(pathToFileURL(join(tjsDir, 'dist/transformers.node.mjs')).href);
const require = createRequire(join(tjsDir, 'package.json'));
const ort = require('onnxruntime-node');
env.localModelPath = dirname(dirname(modelDir)) + '/';
env.allowRemoteModels = false;
const tok = await AutoTokenizer.from_pretrained(basename(dirname(modelDir)) + '/' + basename(modelDir));
const session = await ort.InferenceSession.create(join(modelDir, 'onnx/model.onnx'));
const prompt = JSON.parse(readFileSync(join(modelDir, 'config_sentence_transformers.json'), 'utf8')).prompts?.query ?? '';
const texts = JSON.parse(readFileSync(inPath, 'utf8'));
const out = [];
for (const t of texts) {
  const enc = tok(query ? prompt + t : t, { truncation: true });
  const toI64 = (x) => new ort.Tensor('int64', BigInt64Array.from(x.data, (v) => BigInt(v)), x.dims);
  const feeds = { input_ids: toI64(enc.input_ids), attention_mask: toI64(enc.attention_mask), token_type_ids: toI64(enc.token_type_ids) };
  const res = await session.run(feeds);
  out.push(Array.from(res.sentence_embedding.data));
}
writeFileSync(outPath, JSON.stringify(out));
