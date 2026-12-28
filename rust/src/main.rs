//! thinktank v2: one shared local memory daemon for every AI tool.
//!
//! `thinktank serve` is the MCP stdio server every client config points at.
//! It is a thin client: the shared daemon (started on demand) holds the
//! database and the embedding models once for all sessions.

mod capture;
mod daemon;
mod embed;
mod extract;
mod format;
mod hooks;
mod items;
mod ingest;
mod js;
mod ledger;
mod mcp;
mod merge;
mod project;
mod redact;
mod report;
mod setup;
mod store;
mod tools;
mod vindex;
mod ui;

use daemon::{Client, Paths};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use store::Space;

const USAGE: &str = "thinktank v2 (Rust)

usage: thinktank <command>

  serve                MCP server over stdio (what client configs run)
  daemon               run the shared daemon in the foreground
  status               show the running daemon (pid, clients, memory)
  stop                 ask the running daemon to exit
  call <tool> [json]   call one tool through the daemon and print the reply
  setup --claude|--cursor|--codex|--claude-desktop [--config f] [--dry-run]
                       point a client's MCP config at this binary (backs it up first)
  setup --hooks [--with-prompt] [--config f] [--dry-run] | --remove-hooks
                       add (or remove) thinktank's Claude Code hooks in
                       ~/.claude/settings.json (backs it up first)
  hook <event>         run one hook (session-start, prompt, pre-compact, stop);
                       reads Claude Code's hook JSON on stdin
  capture [on|off]     show, or turn on or off, auto-capture of decisions from
                       transcripts at the end of each turn (Stop hook)
  capture rescore [--dry-run]
                       re-apply the capture rules to the to-confirm queue: dismiss
                       what is already a decision or said before, two rules a message
  report [--day YYYY-MM-DD] [--json] [--write [--if-missing]]
                       the report, on demand: late approvals, decisions to
                       confirm, done per project; --write saves reports/<day>.md
  ingest [options]     read local agent transcripts into memory (opt-in)
                         --dry-run  --file <path>  --limit <n>  --project <p>
  backfill [--space leaf|minilm] [--limit n] | --items
                       embed rows that lack a vector, in the foreground
                       (--items: decisions without an embedding, such as imports)
  check-embeddings [--sample n]
                       re-embed stored rows and compare with stored vectors
  debug-search <query> [--project p] [--space minilm|leaf]
                       ranked ids and scores as JSON (parity diagnostics)
  debug-rank <queries.json> <out.json> [--space s]
                       the same for a list of queries, plus FTS-only rows
  import-tracker <file.jsonl> --project p [--user name]
                       import an approval tracker (idempotent by row id;
                       re-running updates changed rows)
  import-v1-asks       turn v1 'ASK source | from | what | owner | status'
                       memories into ask items (idempotent)
  model [minilm|leaf]  show or set the model searches use (tt_meta.embed_primary);
                       running daemons pick it up on their next call
  tune [--sample n]    compare similarity distributions of the two models and
                       derive the new model's thresholds by quantile matching
  version

Environment: THINKTANK_DB (default ~/.thinktank/thinktank.db), THINKTANK_ALIASES,
THINKTANK_MODELS, THINKTANK_EMBED=minilm|leaf, THINKTANK_IDLE_EXIT_SECS (1800).";

fn arg_after(args: &[String], flag: &str) -> Option<String> {
    args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let paths = Paths::resolve();
    let code = match args.first().map(String::as_str) {
        Some("serve") => serve(paths),
        Some("daemon") => match daemon::run(&paths) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("[thinktank] {e}");
                1
            }
        },
        Some("status") => match daemon::request_existing(&paths, &json!({ "op": "status" })) {
            Ok(v) => {
                println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                0
            }
            Err(e) => {
                println!("{e}");
                1
            }
        },
        Some("stop") => match daemon::request_existing(&paths, &json!({ "op": "shutdown" })) {
            Ok(_) => {
                println!("stopped the daemon for {}", paths.db.display());
                0
            }
            Err(e) => {
                println!("{e}");
                0
            }
        },
        Some("call") => call_cmd(&paths, &args[1..]),
        Some("ingest") => ingest::run_cli(&paths, &args[1..]),
        Some("setup") => setup::run_cli(&args[1..]),
        Some("report") => report::run_cli(&paths, &args[1..]),
        Some("capture") => capture_cmd(&paths, &args[1..]),
        Some("hook") => hooks::run(&paths, &args[1..]),
        Some("backfill") => backfill_cmd(&paths, &args[1..]),
        Some("check-embeddings") => check_embeddings(&paths, &args[1..]),
        Some("debug-search") => debug_search(&paths, &args[1..]),
        Some("debug-index") => debug_index(&paths, &args[1..]),
        Some("debug-rank") => debug_rank(&paths, &args[1..]),
        Some("debug-text") => debug_text(&args[1..]),
        Some("tune") => tune(&paths, &args[1..]),
        Some("debug-embed") => debug_embed(&paths, &args[1..]),
        Some("model") => model_cmd(&paths, &args[1..]),
        Some("import-tracker") => import_cmd(&paths, &args[1..], true),
        Some("import-v1-asks") => import_cmd(&paths, &args[1..], false),
        Some("version") | Some("--version") | Some("-V") => {
            println!("thinktank {}", mcp::SERVER_VERSION);
            0
        }
        _ => {
            eprintln!("{USAGE}");
            2
        }
    };
    std::process::exit(code);
}

/// The MCP stdio loop. Protocol messages are answered here; each tool call
/// goes to the daemon on its own thread, so parallel calls overlap.
fn serve(paths: Paths) -> i32 {
    use std::sync::{Arc, Mutex};
    let tools = Arc::new(mcp::tools());
    let client = Arc::new(Client::for_serve(paths));
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let write = |out: &Mutex<std::io::Stdout>, v: &Value| -> bool {
        let mut o = out.lock().unwrap_or_else(|p| p.into_inner());
        writeln!(o, "{v}").and_then(|_| o.flush()).is_ok()
    };
    let stdin = std::io::stdin();
    eprintln!("[thinktank] MCP server ready on stdio.");
    let mut warmed = false;
    let mut workers = Vec::new();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[thinktank] ignoring a line that is not JSON: {e}");
                continue;
            }
        };
        let Some(method) = msg["method"].as_str().map(str::to_string) else { continue };
        let id = msg.get("id").cloned();
        let has_id = id.is_some();
        let reply = |result: Value| json!({ "result": result, "jsonrpc": "2.0", "id": id });
        let response = match method.as_str() {
            "initialize" => {
                client.set_ident(mcp::identify(&msg["params"]["clientInfo"]));
                Some(reply(mcp::initialize_result(&msg["params"])))
            }
            "ping" => Some(reply(json!({}))),
            "tools/list" => Some(reply(json!({ "tools": *tools }))),
            "tools/call" => {
                let (client, tools, out, msg) = (client.clone(), tools.clone(), out.clone(), msg.clone());
                workers.push(std::thread::spawn(move || {
                    let name = msg["params"]["name"].as_str().unwrap_or("");
                    let tool = tools.as_array().and_then(|a| a.iter().find(|t| t["name"] == name));
                    let result = match tool {
                        None => mcp::text_result(&format!("MCP error -32602: Tool {name} not found"), true),
                        Some(t) => match mcp::validate(t, msg["params"].get("arguments")) {
                            Err(e) => mcp::text_result(&e, true),
                            Ok(args) => match client.call(name, &args) {
                                Ok(text) => mcp::text_result(&text, false),
                                Err(e) => mcp::text_result(&e, true),
                            },
                        },
                    };
                    if msg.get("id").is_some() {
                        let v = json!({ "result": result, "jsonrpc": "2.0", "id": msg["id"] });
                        let mut o = out.lock().unwrap_or_else(|p| p.into_inner());
                        let _ = writeln!(o, "{v}").and_then(|_| o.flush());
                    }
                }));
                workers.retain(|w| !w.is_finished());
                None
            }
            m if m.starts_with("notifications/") => {
                if m == "notifications/initialized" && !warmed {
                    warmed = true;
                    let c = client.clone();
                    std::thread::spawn(move || c.warm());
                }
                None
            }
            _ => id.as_ref().map(|i| {
                json!({ "jsonrpc": "2.0", "id": i, "error": { "code": -32601, "message": "Method not found" } })
            }),
        };
        if let (Some(r), true) = (response, has_id) {
            if !write(&out, &r) {
                break;
            }
        }
    }
    // stdin closed: let calls in flight finish and answer.
    for w in workers {
        let _ = w.join();
    }
    0
}

fn call_cmd(paths: &Paths, args: &[String]) -> i32 {
    let Some(tool) = args.first() else {
        eprintln!("usage: thinktank call <tool> [json-args]");
        return 2;
    };
    let raw = args.get(1).cloned().unwrap_or_else(|| "{}".into());
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("arguments are not JSON: {e}");
            return 2;
        }
    };
    let tools = mcp::tools();
    let Some(t) = tools.as_array().and_then(|a| a.iter().find(|t| t["name"] == tool.as_str())) else {
        eprintln!("no tool {tool}");
        return 2;
    };
    let args = match mcp::validate(t, Some(&parsed)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let client = Client::new(paths.clone());
    client.set_ident(mcp::identify(&json!({ "name": "thinktank-cli", "version": mcp::SERVER_VERSION })));
    match client.call(tool, &args) {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn space_arg(args: &[String]) -> Option<Space> {
    match arg_after(args, "--space").as_deref() {
        Some("leaf") => Some(Space::Leaf),
        Some("minilm") => Some(Space::MiniLm),
        _ => None,
    }
}

fn backfill_cmd(paths: &Paths, args: &[String]) -> i32 {
    let brain = match daemon::open_brain(paths) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    if args.iter().any(|a| a == "--items") {
        // Decisions without an embedding (tracker imports), in the foreground.
        let mut done = 0;
        loop {
            let n = items::embed_missing(&brain, 256);
            done += n;
            if n == 0 {
                break;
            }
        }
        println!("embedded {done} decision(s)");
        return 0;
    }
    let space = space_arg(args).unwrap_or(Space::Leaf);
    let limit: i64 = arg_after(args, "--limit").and_then(|v| v.parse().ok()).unwrap_or(i64::MAX);
    if let Err(e) = brain.embedder(space) {
        eprintln!("model for {} not available: {e}", space.name());
        return 1;
    }
    let t0 = std::time::Instant::now();
    let mut done = 0i64;
    loop {
        let batch = brain.store().missing_vectors(space, 256.min(limit - done)).unwrap_or_default();
        if batch.is_empty() {
            break;
        }
        let vecs: Vec<(i64, Vec<f32>)> = batch
            .iter()
            .filter_map(|(id, text)| brain.embed_doc(space, text).ok().map(|v| (*id, v)))
            .collect();
        let mut s = brain.store();
        let r = s.tx(|st| {
            for (id, v) in &vecs {
                st.put_vector(space, *id, v)?;
            }
            Ok(())
        });
        if let Err(e) = r {
            eprintln!("backfill write failed: {e}");
            return 1;
        }
        done += vecs.len() as i64;
        eprintln!("[thinktank] backfilled {done} rows into {} ({:.1}s)", space.table(), t0.elapsed().as_secs_f64());
        if done >= limit {
            break;
        }
    }
    println!("backfilled {done} rows into {} in {:.1}s", space.table(), t0.elapsed().as_secs_f64());
    0
}

fn check_embeddings(paths: &Paths, args: &[String]) -> i32 {
    let brain = match daemon::open_brain(paths) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let sample: i64 = arg_after(args, "--sample").and_then(|v| v.parse().ok()).unwrap_or(500);
    let space = space_arg(args).unwrap_or(Space::MiniLm);
    let rows: Vec<(i64, String)> = {
        let s = brain.store();
        let mut st = s
            .conn
            .prepare("SELECT id, text FROM memories ORDER BY (id * 2654435761) % 1000003 LIMIT ?")
            .expect("sample query");
        st.query_map([sample], |r| Ok((r.get(0)?, r.get(1)?)))
            .expect("sample rows")
            .filter_map(Result::ok)
            .collect()
    };
    let t0 = std::time::Instant::now();
    let mut cos: Vec<f64> = Vec::new();
    let mut worst: Vec<(f64, i64)> = Vec::new();
    for (id, text) in &rows {
        let Ok(v) = brain.embed_doc(space, text) else {
            eprintln!("model not available");
            return 1;
        };
        let Some(stored) = brain.store().stored_vector(space, *id).ok().flatten() else { continue };
        let c: f64 = v.iter().zip(&stored).map(|(a, b)| (*a as f64) * (*b as f64)).sum();
        cos.push(c);
        worst.push((c, *id));
    }
    let secs = t0.elapsed().as_secs_f64();
    cos.sort_by(|a, b| a.partial_cmp(b).unwrap());
    worst.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    let n = cos.len().max(1);
    let pct = |p: f64| cos[((n as f64 - 1.0) * p).round() as usize];
    println!(
        "{}",
        json!({
            "space": space.name(), "compared": cos.len(),
            "min": cos.first(), "p01": pct(0.01), "median": pct(0.5),
            "below_0.9999": cos.iter().filter(|c| **c < 0.9999).count(),
            "below_0.999": cos.iter().filter(|c| **c < 0.999).count(),
            "worst_ids": worst.iter().take(5).map(|(c, id)| json!([id, c])).collect::<Vec<_>>(),
            "ms_per_embed": secs * 1000.0 / n as f64,
        })
    );
    0
}

/// Compare the in-memory index with sqlite-vec's KNN for a list of queries
/// (`[{"q": ..., "project": ...}]`), globally and in each query's project.
fn debug_index(paths: &Paths, args: &[String]) -> i32 {
    let Some(file) = args.first() else {
        eprintln!("usage: thinktank debug-index <queries.json> [--space minilm|leaf] [--k n]");
        return 2;
    };
    let brain = match daemon::open_brain(paths) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let space = space_arg(args).unwrap_or_else(|| brain.primary());
    let k: usize = arg_after(args, "--k").and_then(|v| v.parse().ok()).unwrap_or(80);
    let qs: Vec<Value> = match std::fs::read_to_string(file).ok().and_then(|t| serde_json::from_str(&t).ok()) {
        Some(Value::Array(a)) => a,
        _ => {
            eprintln!("{file} is not a JSON list");
            return 2;
        }
    };
    let mut vecs = Vec::new();
    let mut scopes: Vec<Vec<String>> = Vec::new();
    for q in &qs {
        let text = q.get("q").or_else(|| q.get("query")).and_then(Value::as_str).unwrap_or("");
        match brain.embed_query(space, text) {
            Ok(v) => vecs.push(v),
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        }
        if let Some(p) = q.get("project").and_then(Value::as_str) {
            if let Ok(v) = brain.store().project_variants(p) {
                if !scopes.contains(&v) && scopes.len() < 25 {
                    scopes.push(v);
                }
            }
        }
    }
    let checked = vindex::self_check(&mut brain.store(), space, &vecs, k, &scopes);
    match checked {
        Ok(v) => {
            println!("{v}");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn debug_search(paths: &Paths, args: &[String]) -> i32 {
    let Some(query) = args.first() else {
        eprintln!("usage: thinktank debug-search <query> [--project p] [--space s]");
        return 2;
    };
    let brain = match daemon::open_brain(paths) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let space = space_arg(args).unwrap_or_else(|| brain.primary());
    let project = arg_after(args, "--project");
    let qvec = match brain.embed_query(space, query) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let th = store::Thresholds::for_space(space);
    let hits = brain
        .store()
        .search(space, query, &qvec, project.as_deref(), 20, Some(th.search_min))
        .unwrap_or_default();
    let rows: Vec<Value> = hits
        .iter()
        .map(|h| json!({ "id": h.mem.id, "score": h.score, "cosine": h.cosine, "distance": h.distance }))
        .collect();
    println!("{}", json!({ "query": query, "space": space.name(), "hits": rows }));
    let _ = std::io::stdout().flush();
    0
}

/// Parity helper: search + FTS-only rows for a list of queries, as JSON
/// (the Rust side of parity/node_rank.mjs).
fn debug_rank(paths: &Paths, args: &[String]) -> i32 {
    let (Some(qpath), Some(opath)) = (args.first(), args.get(1)) else {
        eprintln!("usage: thinktank debug-rank <queries.json> <out.json> [--space s]");
        return 2;
    };
    let brain = match daemon::open_brain(paths) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let space = space_arg(args).unwrap_or(Space::MiniLm);
    let queries: Vec<Value> = std::fs::read_to_string(qpath)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let th = store::Thresholds::for_space(space);
    let mut out = Vec::new();
    for q in &queries {
        let text = q["q"].as_str().unwrap_or("");
        let project = q["project"].as_str();
        let t0 = std::time::Instant::now();
        let qvec = match brain.embed_query(space, text) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };
        let hits = brain.store().search(space, text, &qvec, project, 20, Some(th.search_min)).unwrap_or_default();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let fts = brain.store().debug_fts(text).unwrap_or_default();
        out.push(json!({
            "q": text, "project": project, "ms": ms,
            "hits": hits.iter().map(|h| json!({ "id": h.mem.id, "score": h.score, "cosine": h.cosine })).collect::<Vec<_>>(),
            "fts": fts.iter().map(|(id, sc)| json!({ "id": id, "score": sc })).collect::<Vec<_>>(),
        }));
    }
    if let Err(e) = std::fs::write(opath, Value::Array(out).to_string()) {
        eprintln!("cannot write {opath}: {e}");
        return 1;
    }
    0
}

/// Parity helper: the text functions over a list of inputs, as JSON (the
/// Rust side of parity/node_text.mjs).
fn debug_text(args: &[String]) -> i32 {
    let (Some(ip), Some(op)) = (args.first(), args.get(1)) else {
        eprintln!("usage: thinktank debug-text <in.json> <out.json>");
        return 2;
    };
    let input: Value = match std::fs::read_to_string(ip).ok().and_then(|s| serde_json::from_str(&s).ok()) {
        Some(v) => v,
        None => {
            eprintln!("cannot read {ip}");
            return 1;
        }
    };
    let texts: Vec<Value> = input["texts"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|t| {
            let t = t.as_str().unwrap_or("");
            let r = redact::redact_secrets(t);
            json!({
                "redact": r.text,
                "found": r.found,
                "sentences": extract::split_sentences(t),
                "classify": extract::classify(t),
                "trivial": extract::is_trivial_note(t),
                "noise": extract::is_noise(t),
                "chunks": extract::chunk_note(t, 300),
                "note": extract::note_candidates(t, None).iter().map(|c| json!([c.text, c.kind])).collect::<Vec<_>>(),
            })
        })
        .collect();
    let pairs: Vec<Value> = input["pairs"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|p| {
            let a = p[0].as_str().unwrap_or("");
            let b = p[1].as_str().unwrap_or("");
            json!([merge::contradicts(a, b), merge::adds_information(a, b)])
        })
        .collect();
    let projects: Vec<Value> = input["projects"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|p| json!(project::project_key(p.as_str().unwrap_or(""))))
        .collect();
    let out = json!({ "texts": texts, "pairs": pairs, "projects": projects });
    match std::fs::write(op, out.to_string()) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("cannot write {op}: {e}");
            1
        }
    }
}

/// The cosine in `sorted_b` at the same quantile as `x` has in `sorted_a`.
fn quantile_map(sorted_a: &[f64], sorted_b: &[f64], x: f64) -> f64 {
    if sorted_a.is_empty() || sorted_b.is_empty() {
        return x;
    }
    let below = sorted_a.partition_point(|v| *v < x) as f64 / sorted_a.len() as f64;
    let i = ((sorted_b.len() - 1) as f64 * below).round() as usize;
    sorted_b[i.min(sorted_b.len() - 1)]
}

/// Threshold tuning for the new model: nearest-neighbour cosines (what the
/// dedupe and conflict gates see) and query-to-top-hit cosines (what the
/// search floor sees), under both models, on the same sample.
fn tune(paths: &Paths, args: &[String]) -> i32 {
    let brain = match daemon::open_brain(paths) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    if !brain.leaf_available() {
        eprintln!("the new model is not installed");
        return 1;
    }
    let sample: i64 = arg_after(args, "--sample").and_then(|v| v.parse().ok()).unwrap_or(1500);
    let rows: Vec<(i64, String, Option<String>)> = {
        let s = brain.store();
        let mut st = s
            .conn
            .prepare("SELECT id, text, project FROM memories WHERE status = 'active' ORDER BY (id * 2654435761) % 1000003 LIMIT ?")
            .expect("sample");
        st.query_map([sample], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).expect("rows").filter_map(Result::ok).collect()
    };
    let mut nn = [Vec::new(), Vec::new()];
    let mut qtop = [Vec::new(), Vec::new()];
    let mut unrelated = [Vec::new(), Vec::new()];
    let spaces = [Space::MiniLm, Space::Leaf];
    for (i, (id, text, project)) in rows.iter().enumerate() {
        let other = rows[(i * 31 + 7) % rows.len()].0;
        for (k, space) in spaces.iter().enumerate() {
            let Ok(Some(v)) = brain.store().stored_vector(*space, *id) else { continue };
            // Nearest other memory in the same project (dedupe/conflict view).
            if let Ok(h) = brain.store().find_nearest(*space, &v, project.as_deref(), 2) {
                if let Some((_, _, c)) = h.iter().find(|(m, _, _)| m.id != *id) {
                    nn[k].push(*c);
                }
            }
            // A short query made of the memory's first words (search view).
            let q: String = text.split_whitespace().take(6).collect::<Vec<_>>().join(" ");
            if let Ok(qv) = brain.embed_query(*space, &q) {
                // The same query against an unrelated memory (what the floor must cut).
                if let Ok(Some(ov)) = brain.store().stored_vector(*space, other) {
                    if other != *id {
                        unrelated[k].push(qv.iter().zip(&ov).map(|(a, b)| (*a as f64) * (*b as f64)).sum::<f64>());
                    }
                }
                if let Ok(h) = brain.store().search(*space, &q, &qv, None, 5, None) {
                    if let Some(c) = h.iter().filter_map(|x| x.cosine).last() {
                        qtop[k].push(c);
                    }
                }
            }
        }
    }
    for v in nn.iter_mut().chain(qtop.iter_mut()).chain(unrelated.iter_mut()) {
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    }
    let pct = |v: &Vec<f64>, p: f64| if v.is_empty() { 0.0 } else { v[((v.len() - 1) as f64 * p).round() as usize] };
    let m = store::Thresholds::for_space(Space::MiniLm);
    let out = json!({
        "sample": rows.len(),
        "nn_minilm": { "p10": pct(&nn[0], 0.1), "p50": pct(&nn[0], 0.5), "p90": pct(&nn[0], 0.9), "p99": pct(&nn[0], 0.99),
                       "share_at_or_above_dedupe": nn[0].iter().filter(|c| **c >= m.dedupe).count() as f64 / nn[0].len().max(1) as f64 },
        "nn_leaf": { "p10": pct(&nn[1], 0.1), "p50": pct(&nn[1], 0.5), "p90": pct(&nn[1], 0.9), "p99": pct(&nn[1], 0.99) },
        "query_fifth_hit_minilm": { "p10": pct(&qtop[0], 0.1), "p50": pct(&qtop[0], 0.5) },
        "query_fifth_hit_leaf": { "p10": pct(&qtop[1], 0.1), "p50": pct(&qtop[1], 0.5) },
        "unrelated_minilm": { "p50": pct(&unrelated[0], 0.5), "p90": pct(&unrelated[0], 0.9), "p99": pct(&unrelated[0], 0.99),
                              "share_below_search_min": unrelated[0].iter().filter(|c| **c < m.search_min).count() as f64 / unrelated[0].len().max(1) as f64 },
        "unrelated_leaf": { "p50": pct(&unrelated[1], 0.5), "p90": pct(&unrelated[1], 0.9), "p99": pct(&unrelated[1], 0.99) },
        "suggested_leaf": {
            "dedupe": quantile_map(&nn[0], &nn[1], m.dedupe),
            "conflict_min": quantile_map(&nn[0], &nn[1], m.conflict_min),
            "search_min": quantile_map(&unrelated[0], &unrelated[1], m.search_min),
            "related_min": quantile_map(&unrelated[0], &unrelated[1], m.related_min),
        },
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    0
}

fn capture_cmd(paths: &Paths, args: &[String]) -> i32 {
    let brain = match daemon::open_brain(paths) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    if args.first().map(String::as_str) == Some("rescore") {
        let dry = args.iter().any(|a| a == "--dry-run");
        return match capture::rescore(&brain, dry) {
            Ok(v) => {
                println!("{v}");
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        };
    }
    let conn = &brain.store().conn;
    match args.first().map(String::as_str) {
        Some(v @ ("on" | "off")) => match ledger::meta_set(conn, "capture", v) {
            Ok(()) => {
                println!("auto-capture is {v}{}", if v == "off" { " (the Stop hook now does nothing; hooks stay installed)" } else { "" });
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
        None | Some("status") => {
            let n: i64 = conn
                .query_row("SELECT COUNT(*) FROM items WHERE kind = 'capture' AND status = 'to_confirm'", [], |r| r.get(0))
                .unwrap_or(0);
            println!("auto-capture is {}; {n} to confirm", if capture::enabled(conn) { "on" } else { "off" });
            0
        }
        Some(other) => {
            eprintln!("unknown capture command {other}; use on, off or status");
            2
        }
    }
}

fn model_cmd(paths: &Paths, args: &[String]) -> i32 {
    let brain = match daemon::open_brain(paths) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    match args.first().map(String::as_str) {
        None => {
            let (mv, lv) = {
                let s = brain.store();
                (s.count_vectors(Space::MiniLm).unwrap_or(0), s.count_vectors(Space::Leaf).unwrap_or(0))
            };
            println!(
                "search model: {}\nminilm vectors: {mv}\nleaf vectors: {lv}\nleaf installed: {}",
                brain.primary().name(),
                brain.leaf_available()
            );
            0
        }
        Some(m @ ("minilm" | "leaf")) => {
            if m == "leaf" && !brain.leaf_available() {
                eprintln!("the leaf model is not installed under {}", brain.leaf_dir.display());
                return 1;
            }
            match ledger::meta_set(&brain.store().conn, "embed_primary", m) {
                Ok(()) => {
                    println!("searches now use {m}");
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        Some(other) => {
            eprintln!("unknown model {other}; use minilm or leaf");
            2
        }
    }
}

/// Parity helper: embeddings for a list of texts (documents, or queries
/// with `--query`), as JSON arrays.
fn debug_embed(paths: &Paths, args: &[String]) -> i32 {
    let (Some(ip), Some(op)) = (args.first(), args.get(1)) else {
        eprintln!("usage: thinktank debug-embed <in.json> <out.json> [--space s] [--query]");
        return 2;
    };
    let space = space_arg(args).unwrap_or(Space::MiniLm);
    let query = args.iter().any(|a| a == "--query");
    let dir = match space {
        Space::MiniLm => paths.minilm_dir(),
        Space::Leaf => paths.leaf_dir(),
    };
    let emb = match embed::Embedder::load(&dir) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let texts: Vec<String> = std::fs::read_to_string(ip).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let t0 = std::time::Instant::now();
    let out: Vec<Vec<f32>> = texts.iter().map(|t| if query { emb.embed_query(t) } else { emb.embed(t) }).collect();
    eprintln!("{} texts in {:.1}s, dim {}", texts.len(), t0.elapsed().as_secs_f64(), emb.dim());
    match std::fs::write(op, serde_json::to_string(&out).unwrap_or_default()) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn import_cmd(paths: &Paths, args: &[String], tracker: bool) -> i32 {
    let brain = match daemon::open_brain(paths) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let r = if tracker {
        let Some(file) = args.first() else {
            eprintln!("usage: thinktank import-tracker <file.jsonl> --project <p> [--user <name>]");
            return 2;
        };
        let Some(project) = arg_after(args, "--project") else {
            eprintln!("usage: thinktank import-tracker <file.jsonl> --project <p> [--user <name>]");
            return 2;
        };
        let user = arg_after(args, "--user").or_else(|| std::env::var("THINKTANK_USER").ok()).unwrap_or_else(|| "user".into());
        items::import_tracker(&brain, std::path::Path::new(file), &project, &user)
    } else {
        items::import_v1_asks(&brain)
    };
    match r {
        Ok(rep) => {
            println!("{}", serde_json::to_string(&rep).unwrap_or_default());
            0
        }
        Err(e) => {
            eprintln!("import failed: {e}");
            1
        }
    }
}
