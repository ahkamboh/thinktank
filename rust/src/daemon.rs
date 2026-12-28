//! The one shared daemon and the link `thinktank serve` uses to reach it.
//!
//! The daemon owns the only database connection and the embedding models,
//! once for every session on the machine. Clients talk to it over a unix
//! socket (macOS, Linux) or 127.0.0.1 with a per-user token file (Windows),
//! one JSON object per line. A client that finds no daemon starts one,
//! detached, with a minimal environment (so the daemon never holds the
//! calling app's tokens). A second daemon exits at once: a file lock keeps
//! it to one per database.

use crate::ledger::{self, Ident};
use crate::store::{Space, Store};
use crate::tools::{self, Brain};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(unix)]
type Stream = std::os::unix::net::UnixStream;
#[cfg(windows)]
type Stream = std::net::TcpStream;

/// Where everything lives for one database.
#[derive(Clone, Debug)]
pub struct Paths {
    pub db: PathBuf,
    pub dir: PathBuf,
    pub aliases: PathBuf,
    pub socket: PathBuf,
    pub lock: PathBuf,
    pub log: PathBuf,
    pub port_file: PathBuf,
    pub models: PathBuf,
}

/// `~/.thinktank` (or `%LOCALAPPDATA%\thinktank`).
pub fn default_home() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(d) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(d).join("thinktank");
        }
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".thinktank")
}

impl Paths {
    pub fn resolve() -> Self {
        let env = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let db = env("THINKTANK_DB").map(PathBuf::from).unwrap_or_else(|| default_home().join("thinktank.db"));
        let dir = db.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
        let aliases = env("THINKTANK_ALIASES").map(PathBuf::from).unwrap_or_else(|| dir.join("aliases.json"));
        let socket = env("THINKTANK_SOCKET").map(PathBuf::from).unwrap_or_else(|| dir.join("daemon.sock"));
        let models = env("THINKTANK_MODELS").map(PathBuf::from).unwrap_or_else(|| default_home().join("models"));
        Paths {
            lock: dir.join("daemon.lock"),
            log: dir.join("daemon.log"),
            port_file: dir.join("daemon.port"),
            db,
            dir,
            aliases,
            socket,
            models,
        }
    }

    pub fn minilm_dir(&self) -> PathBuf {
        self.models.join("Xenova").join("all-MiniLM-L6-v2")
    }

    pub fn leaf_dir(&self) -> PathBuf {
        self.models.join("MongoDB").join("mdbr-leaf-ir")
    }
}

pub fn open_brain(paths: &Paths) -> Result<Brain, String> {
    if std::env::var("THINKTANK_ENCRYPT").is_ok_and(|v| matches!(v.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on")) {
        return Err("THINKTANK_ENCRYPT is set: v2 does not support the Node edition's at-rest encryption yet; use the Node command for this database".into());
    }
    let store = Store::open(&paths.db, &paths.aliases)?;
    Ok(Brain::new(store, Vec::new(), paths.minilm_dir(), paths.leaf_dir()))
}

/// The daemon's brain: the writer plus a pool of read-only connections.
pub fn open_daemon_brain(paths: &Paths) -> Result<Brain, String> {
    if std::env::var("THINKTANK_ENCRYPT").is_ok_and(|v| matches!(v.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on")) {
        return Err("THINKTANK_ENCRYPT is set: v2 does not support the Node edition's at-rest encryption yet; use the Node command for this database".into());
    }
    let store = Store::open(&paths.db, &paths.aliases)?;
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 8);
    let readers = (0..n).map(|_| Store::open_reader(&paths.db, &paths.aliases)).collect::<Result<Vec<_>, _>>()?;
    Ok(Brain::new(store, readers, paths.minilm_dir(), paths.leaf_dir()))
}

// ---------------------------------------------------------------------------
// Client side
// ---------------------------------------------------------------------------

pub struct Link {
    reader: BufReader<Stream>,
    writer: Stream,
    next_id: u64,
}

impl Link {
    fn connect(paths: &Paths) -> std::io::Result<Self> {
        Self::connect_as(paths, "cli")
    }

    /// `mode` is "serve" for an MCP stdio client (its session leaves the
    /// board when the link closes) or "cli" for one-off calls and hooks
    /// (presence then just expires after now_ttl_minutes).
    fn connect_as(paths: &Paths, mode: &str) -> std::io::Result<Self> {
        Self::connect_within(paths, mode, Duration::from_secs(120))
    }

    fn connect_within(paths: &Paths, mode: &str, timeout: Duration) -> std::io::Result<Self> {
        #[cfg(unix)]
        let (s, token) = (Stream::connect(&paths.socket)?, String::new());
        #[cfg(windows)]
        let (s, token) = {
            let raw = std::fs::read_to_string(&paths.port_file)?;
            let mut it = raw.split_whitespace();
            let port: u16 = it.next().and_then(|p| p.parse().ok()).ok_or_else(|| std::io::Error::other("bad port file"))?;
            let token = it.next().unwrap_or("").to_string();
            (Stream::connect(("127.0.0.1", port))?, token)
        };
        s.set_read_timeout(Some(timeout))?;
        let writer = s.try_clone()?;
        let mut link = Link { reader: BufReader::new(s), writer, next_id: 1 };
        let hello = link.request(&json!({ "op": "hello", "token": token, "version": crate::mcp::SERVER_VERSION, "mode": mode }))?;
        if hello["ok"] != json!(true) {
            return Err(std::io::Error::other(hello["error"].as_str().unwrap_or("daemon refused").to_string()));
        }
        Ok(link)
    }

    fn request(&mut self, msg: &Value) -> std::io::Result<Value> {
        let mut m = msg.clone();
        m["id"] = json!(self.next_id);
        self.next_id += 1;
        let mut line = m.to_string();
        line.push('\n');
        self.writer.write_all(line.as_bytes())?;
        self.writer.flush()?;
        let mut resp = String::new();
        if self.reader.read_line(&mut resp)? == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "daemon closed the link"));
        }
        serde_json::from_str(&resp).map_err(std::io::Error::other)
    }
}

/// Start a detached daemon for these paths.
fn spawn_daemon(paths: &Paths) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    let exe = std::env::current_exe()?;
    std::fs::create_dir_all(&paths.dir)?;
    let log = std::fs::OpenOptions::new().create(true).append(true).open(&paths.log)?;
    let mut cmd = Command::new(exe);
    cmd.arg("daemon").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::from(log)).current_dir(&paths.dir);
    // A minimal environment: the daemon needs its paths, nothing else.
    cmd.env_clear();
    for k in [
        "HOME", "USERPROFILE", "LOCALAPPDATA", "TMPDIR", "TEMP", "TMP", "SystemRoot", "PATH",
        "THINKTANK_DB", "THINKTANK_ALIASES", "THINKTANK_SOCKET", "THINKTANK_MODELS", "THINKTANK_EMBED",
        "THINKTANK_PORTABLE_MATH", "THINKTANK_IDLE_EXIT_SECS", "THINKTANK_ENCRYPT", "THINKTANK_PROFILE", "THINKTANK_INDEX",
    ] {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and has no preconditions here.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    cmd.spawn().map(|_| ())
}

/// Connect to the daemon, starting it if needed (waits up to 20 s).
pub fn connect_or_start(paths: &Paths, mode: &str) -> Result<Link, String> {
    if let Ok(l) = Link::connect_as(paths, mode) {
        return Ok(l);
    }
    spawn_daemon(paths).map_err(|e| format!("could not start the thinktank daemon: {e}"))?;
    let start = Instant::now();
    let mut last = String::new();
    while start.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(25));
        match Link::connect_as(paths, mode) {
            Ok(l) => return Ok(l),
            Err(e) => last = e.to_string(),
        }
    }
    Err(format!("the thinktank daemon did not come up ({last}); see {}", paths.log.display()))
}

/// A client's links to the daemon: a small pool, so parallel tool calls
/// from one MCP client run in parallel. A broken link is dropped and the
/// call retried once on a fresh one (restarting the daemon if needed).
pub struct Client {
    paths: Paths,
    mode: &'static str,
    links: Mutex<Vec<Link>>,
    ident: Mutex<Ident>,
}

impl Client {
    /// A client for one-off calls and hooks.
    pub fn new(paths: Paths) -> Self {
        Client { paths, mode: "cli", links: Mutex::new(Vec::new()), ident: Mutex::new(Ident::default()) }
    }

    /// The MCP stdio client: its session leaves the board when it exits.
    pub fn for_serve(paths: Paths) -> Self {
        Client { paths, mode: "serve", links: Mutex::new(Vec::new()), ident: Mutex::new(Ident::default()) }
    }

    pub fn set_ident(&self, ident: Ident) {
        *self.ident.lock().unwrap_or_else(|p| p.into_inner()) = ident.clone();
        let mut links = self.links.lock().unwrap_or_else(|p| p.into_inner());
        links.retain_mut(|l| l.request(&json!({ "op": "ident", "ident": ident })).is_ok());
    }

    fn take(&self) -> Result<Link, String> {
        if let Some(l) = self.links.lock().unwrap_or_else(|p| p.into_inner()).pop() {
            return Ok(l);
        }
        let mut l = connect_or_start(&self.paths, self.mode)?;
        let ident = self.ident.lock().unwrap_or_else(|p| p.into_inner()).clone();
        l.request(&json!({ "op": "ident", "ident": ident })).map_err(|e| e.to_string())?;
        Ok(l)
    }

    fn send(&self, msg: &Value) -> Result<Value, String> {
        for attempt in 0..2 {
            let mut l = self.take()?;
            match l.request(msg) {
                Ok(v) => {
                    self.links.lock().unwrap_or_else(|p| p.into_inner()).push(l);
                    return Ok(v);
                }
                Err(e) => {
                    if attempt == 1 {
                        return Err(format!("lost the thinktank daemon: {e}"));
                    }
                }
            }
        }
        Err("unreachable".into())
    }

    /// Make sure a daemon is up (called right after initialize, so the
    /// first tool call finds the model already loading).
    pub fn warm(&self) {
        let _ = self.send(&json!({ "op": "warm" }));
    }

    pub fn raw(&self, msg: &Value) -> Result<Value, String> {
        self.send(msg)
    }

    pub fn call(&self, tool: &str, args: &Value) -> Result<String, String> {
        let v = self.send(&json!({ "op": "call", "tool": tool, "args": args }))?;
        if v["ok"] == json!(true) {
            Ok(v["text"].as_str().unwrap_or("").to_string())
        } else {
            Err(v["error"].as_str().unwrap_or("daemon error").to_string())
        }
    }
}

/// One quick request to a running daemon (hooks): never starts one and
/// gives up after `ms`.
pub fn request_quick(paths: &Paths, msg: &Value, ms: u64) -> Result<Value, String> {
    let mut l = Link::connect_within(paths, "cli", Duration::from_millis(ms)).map_err(|e| e.to_string())?;
    l.request(msg).map_err(|e| e.to_string())
}

/// One request to a running daemon, without starting one.
pub fn request_existing(paths: &Paths, msg: &Value) -> Result<Value, String> {
    let mut l = Link::connect(paths).map_err(|e| format!("no daemon running for {} ({e})", paths.db.display()))?;
    l.request(msg).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Daemon side
// ---------------------------------------------------------------------------

struct State {
    brain: Arc<Brain>,
    bus: Arc<crate::ui::Bus>,
    started: Instant,
    clients: AtomicUsize,
    busy: AtomicUsize,
    calls: AtomicUsize,
    last_activity: AtomicI64,
    token: String,
    capture: Mutex<std::sync::mpsc::Sender<crate::capture::Job>>,
}

fn rss_bytes() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        // proc_pidinfo(PROC_PIDTASKINFO) gives the resident size.
        #[repr(C)]
        #[derive(Default)]
        struct TaskInfo {
            virtual_size: u64,
            resident_size: u64,
            total_user: u64,
            total_system: u64,
            threads_user: u64,
            threads_system: u64,
            policy: i32,
            faults: i32,
            pageins: i32,
            cow_faults: i32,
            messages_sent: i32,
            messages_received: i32,
            syscalls_mach: i32,
            syscalls_unix: i32,
            csw: i32,
            threadnum: i32,
            numrunning: i32,
            priority: i32,
        }
        extern "C" {
            fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut libc::c_void, size: i32) -> i32;
        }
        let mut ti = TaskInfo::default();
        let size = std::mem::size_of::<TaskInfo>() as i32;
        // SAFETY: the buffer is a properly sized, writable TaskInfo.
        let n = unsafe { proc_pidinfo(std::process::id() as i32, 4, 0, &mut ti as *mut _ as *mut libc::c_void, size) };
        if n == size {
            return Some(ti.resident_size);
        }
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

fn handle(state: &State, ident: &mut Ident, msg: &Value) -> Value {
    let id = msg["id"].clone();
    let ok = |v: Value| {
        let mut v = v;
        v["id"] = id.clone();
        v["ok"] = json!(true);
        v
    };
    match msg["op"].as_str().unwrap_or("") {
        "ident" => {
            if let Ok(i) = serde_json::from_value::<Ident>(msg["ident"].clone()) {
                *ident = i;
                let s = state.brain.store();
                let _ = ledger::touch(&s.conn, ident, None);
            }
            ok(json!({}))
        }
        "warm" => {
            let _ = state.brain.embedder(state.brain.primary());
            ok(json!({}))
        }
        "call" => {
            state.busy.fetch_add(1, Ordering::SeqCst);
            state.calls.fetch_add(1, Ordering::Relaxed);
            let tool = msg["tool"].as_str().unwrap_or("").to_string();
            let args = msg["args"].clone();
            let t0 = Instant::now();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| tools::call(&state.brain, ident, &tool, &args)));
            state.busy.fetch_sub(1, Ordering::SeqCst);
            state.last_activity.store(crate::js::now_ms(), Ordering::Relaxed);
            eprintln!("[thinktank] {tool} {}ms", t0.elapsed().as_millis());
            let mut v = match result {
                Ok(Ok(text)) => json!({ "ok": true, "text": text }),
                Ok(Err(err)) => json!({ "ok": false, "error": err }),
                Err(_) => json!({ "ok": false, "error": "internal error in thinktank (see daemon.log)" }),
            };
            v["id"] = id;
            v
        }
        "status" => {
            let (mv, mv2, sv, db) = {
                let s = state.brain.store();
                (
                    s.count_vectors(Space::MiniLm).unwrap_or(-1),
                    s.count_vectors(Space::Leaf).unwrap_or(-1),
                    s.sqlite_version(),
                    s.db_path.display().to_string(),
                )
            };
            let space = state.brain.primary().name();
            ok(json!({
                "pid": std::process::id(),
                "version": crate::mcp::SERVER_VERSION,
                "uptime_s": state.started.elapsed().as_secs(),
                "clients": state.clients.load(Ordering::Relaxed),
                "calls": state.calls.load(Ordering::Relaxed),
                "rss_bytes": rss_bytes(),
                "db": db,
                "space": space,
                "vectors_minilm": mv,
                "vectors_leaf": mv2,
                "sqlite": sv,
                "index": state.brain.accel().map(|a| a.stats()),
            }))
        }
        "capture" => {
            // Stop hook: queue the transcript for a background scan and say
            // what this session leaves open. Answers at once.
            let (on, warn) = {
                let r = state.brain.reader();
                let on = crate::capture::enabled(&r.conn);
                let sessions: Vec<String> = [&msg["session"], &msg["transcript_session"]]
                    .iter()
                    .filter_map(|v| v.as_str())
                    .filter(|v| !v.is_empty())
                    .map(str::to_string)
                    .collect();
                let warn = if on { crate::capture::warn(&r.conn, &sessions).unwrap_or(Value::Null) } else { Value::Null };
                (on, warn)
            };
            if !on {
                return ok(json!({ "enabled": false }));
            }
            let path = msg["path"].as_str().map(std::path::PathBuf::from).filter(|p| p.extension().is_some_and(|x| x == "jsonl") && p.is_file());
            let queued = path.is_some_and(|path| {
                let job = crate::capture::Job {
                    path,
                    session: msg["session"].as_str().map(str::to_string),
                    project: msg["project"].as_str().map(str::to_string),
                };
                state.capture.lock().unwrap_or_else(|p| p.into_inner()).send(job).is_ok()
            });
            state.last_activity.store(crate::js::now_ms(), Ordering::Relaxed);
            ok(json!({ "enabled": true, "queued": queued, "warn": warn }))
        }
        "step" => {
            // The step hook: what a session just did. Memory only; presence
            // is written at most once a minute per session.
            let Some(session) = msg["session"].as_str().filter(|s| !s.is_empty()) else { return ok(json!({})) };
            let step = crate::format::clip(&crate::capture::scrub(msg["step"].as_str().unwrap_or("")), 80);
            let tool = crate::format::clip(msg["tool"].as_str().unwrap_or(""), 60);
            let project = msg["project"].as_str().map(str::to_string);
            let now = crate::js::now_ms();
            let touch = {
                let mut steps = state.brain.steps.lock().unwrap_or_else(|p| p.into_inner());
                let e = steps.entry(session.to_string()).or_default();
                e.step = step;
                e.tool = tool;
                e.ms = now;
                if project.is_some() {
                    e.project = project.clone();
                }
                let due = now - e.touched > 60_000;
                if due {
                    e.touched = now;
                }
                due
            };
            if touch {
                let who = Ident { session: Some(session.to_string()), agent: Some("claude-code".into()), ..Default::default() };
                let _ = ledger::touch(&state.brain.store().conn, &who, project.as_deref());
            }
            ok(json!({}))
        }
        "session_writes" => {
            // How many thinktank writes a session made since a time (Stop hook).
            let n: i64 = state
                .brain
                .reader()
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE session = ? AND ts >= ? AND (type LIKE 'memory.%' OR type LIKE 'item.%' OR type = 'now.task')",
                    rusqlite::params![msg["session"].as_str().unwrap_or(""), msg["since"].as_i64().unwrap_or(0)],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            ok(json!({ "count": n }))
        }
        "shutdown" => {
            eprintln!("[thinktank] shutdown requested");
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                std::process::exit(0);
            });
            ok(json!({ "stopping": true }))
        }
        other => json!({ "id": id, "ok": false, "error": format!("unknown op {other}") }),
    }
}

fn serve_conn(state: Arc<State>, stream: Stream) {
    let Ok(writer) = stream.try_clone() else { return };
    let writer = Arc::new(Mutex::new(writer));
    let write = |w: &Mutex<Stream>, v: &Value| -> bool {
        let mut g = w.lock().unwrap_or_else(|p| p.into_inner());
        writeln!(g, "{v}").and_then(|_| g.flush()).is_ok()
    };
    let mut reader = BufReader::new(stream);
    let mut ident = Ident::default();
    let mut line = String::new();
    // The first message must be hello (with the token on Windows).
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let hello: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
    let good = hello["op"] == "hello" && (state.token.is_empty() || hello["token"].as_str() == Some(state.token.as_str()));
    // A UI connection is read-only: ui.* and status, nothing else.
    let ui_role = hello["role"] == "ui";
    // Only an MCP serve link ends its session's presence when it closes.
    let ends_presence = hello["mode"] == "serve";
    let reply = if good {
        json!({ "id": hello["id"], "ok": true, "version": crate::mcp::SERVER_VERSION, "pid": std::process::id(), "role": if ui_role { "ui" } else { "agent" } })
    } else {
        json!({ "id": hello["id"], "ok": false, "error": "bad hello" })
    };
    if !write(&writer, &reply) || !good {
        return;
    }
    state.clients.fetch_add(1, Ordering::SeqCst);
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let op = msg["op"].as_str().unwrap_or("").to_string();
        let resp = if op.starts_with("ui.") || (ui_role && op == "status") {
            if ui_role && !crate::ui::allowed(&op) {
                json!({ "id": msg["id"], "ok": false, "error": "read-only" })
            } else if op == "ui.subscribe" {
                let topics: Vec<String> = msg["topics"]
                    .as_array()
                    .map(|t| t.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                    .unwrap_or_else(|| ["now", "task", "decision", "audit", "summary"].iter().map(|s| s.to_string()).collect());
                let rx = state.bus.subscribe(topics);
                let w = writer.clone();
                std::thread::spawn(move || {
                    for m in rx {
                        let mut g = w.lock().unwrap_or_else(|p| p.into_inner());
                        if writeln!(g, "{m}").and_then(|_| g.flush()).is_err() {
                            break;
                        }
                    }
                });
                json!({ "id": msg["id"], "ok": true, "data": { "subscribed": true } })
            } else if op == "status" {
                let mut v = handle(&state, &mut ident, &msg);
                v["data"] = v.clone();
                v
            } else {
                match crate::ui::handle(&state.brain, &op, &msg) {
                    Ok(data) => json!({ "id": msg["id"], "ok": true, "data": data }),
                    Err(err) => json!({ "id": msg["id"], "ok": false, "error": err }),
                }
            }
        } else if ui_role {
            json!({ "id": msg["id"], "ok": false, "error": "read-only" })
        } else {
            handle(&state, &mut ident, &msg)
        };
        if !write(&writer, &resp) {
            break;
        }
    }
    state.clients.fetch_sub(1, Ordering::SeqCst);
    state.last_activity.store(crate::js::now_ms(), Ordering::Relaxed);
    if !ui_role && ends_presence {
        let s = state.brain.store();
        let _ = ledger::leave(&s.conn, &ident);
    }
}

fn exe_stamp() -> Option<std::time::SystemTime> {
    std::env::current_exe().ok().and_then(|p| std::fs::metadata(p).ok()).and_then(|m| m.modified().ok())
}

/// Run the daemon in the foreground until stopped.
pub fn run(paths: &Paths) -> Result<(), String> {
    std::fs::create_dir_all(&paths.dir).map_err(|e| e.to_string())?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&paths.lock)
        .map_err(|e| e.to_string())?;
    if lock.try_lock().is_err() {
        eprintln!("[thinktank] a daemon is already running for {}", paths.db.display());
        return Ok(());
    }
    let brain = open_daemon_brain(paths)?;

    #[cfg(unix)]
    let listener = {
        let _ = std::fs::remove_file(&paths.socket);
        let l = std::os::unix::net::UnixListener::bind(&paths.socket).map_err(|e| format!("cannot listen on {}: {e}", paths.socket.display()))?;
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&paths.socket, std::fs::Permissions::from_mode(0o600));
        l
    };
    #[cfg(windows)]
    let (listener, token) = {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
        let port = l.local_addr().map_err(|e| e.to_string())?.port();
        let token = format!("{}{}", ledger::ulid(), ledger::ulid());
        std::fs::write(&paths.port_file, format!("{port} {token}\n")).map_err(|e| e.to_string())?;
        (l, token)
    };
    #[cfg(unix)]
    let token = String::new();

    let brain = Arc::new(brain);
    let bus = Arc::new(crate::ui::Bus::default());
    {
        let (b, u) = (brain.clone(), bus.clone());
        std::thread::spawn(move || crate::ui::run_push_loop(b, u));
    }
    let (capture_tx, capture_rx) = std::sync::mpsc::channel::<crate::capture::Job>();
    let state = Arc::new(State {
        brain,
        bus,
        started: Instant::now(),
        clients: AtomicUsize::new(0),
        busy: AtomicUsize::new(0),
        calls: AtomicUsize::new(0),
        last_activity: AtomicI64::new(crate::js::now_ms()),
        token,
        capture: Mutex::new(capture_tx),
    });
    // Auto-capture: one background worker, so hooks never wait on a scan.
    {
        let st = state.clone();
        std::thread::spawn(move || capture_worker(st, capture_rx));
    }
    eprintln!("[thinktank] daemon {} pid {} on {}", crate::mcp::SERVER_VERSION, std::process::id(), paths.db.display());

    // Load the search model now, so the first query is fast.
    {
        let st = state.clone();
        std::thread::spawn(move || {
            let t0 = Instant::now();
            match st.brain.embedder(st.brain.primary()) {
                Ok(_) => eprintln!("[thinktank] model ready in {}ms", t0.elapsed().as_millis()),
                Err(e) => eprintln!("[thinktank] model not loaded: {e}"),
            }
            // Then the search model's in-memory index, in the background and
            // a moment later, so it doesn't slow the first search after a start.
            if let Some(a) = st.brain.accel() {
                a.prepare();
                std::thread::sleep(Duration::from_millis(1500));
                a.warm(st.brain.primary());
            }
        });
    }
    // Housekeeping: vector backfill, self-audit, idle exit, binary updates.
    {
        let st = state.clone();
        std::thread::spawn(move || housekeeping(st));
    }

    for conn in listener.incoming() {
        match conn {
            Ok(s) => {
                let st = state.clone();
                // Small stacks: hundreds of idle agent links stay cheap.
                let spawned = std::thread::Builder::new().stack_size(512 * 1024).spawn(move || serve_conn(st, s));
                if let Err(e) = spawned {
                    eprintln!("[thinktank] could not start a connection thread: {e}");
                }
            }
            Err(e) => eprintln!("[thinktank] accept failed: {e}"),
        }
    }
    Ok(())
}

fn capture_worker(state: Arc<State>, rx: std::sync::mpsc::Receiver<crate::capture::Job>) {
    while let Ok(first) = rx.recv() {
        // Several turns may have ended meanwhile: one scan per transcript.
        let mut jobs = vec![first];
        while let Ok(j) = rx.try_recv() {
            if let Some(k) = jobs.iter_mut().find(|k| k.path == j.path) {
                *k = j;
            } else {
                jobs.push(j);
            }
        }
        for job in jobs {
            state.busy.fetch_add(1, Ordering::SeqCst);
            let t0 = Instant::now();
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _jobs = ledger::JOBS.lock().unwrap_or_else(|p| p.into_inner());
                crate::capture::scan(&state.brain, &job)
            }));
            state.busy.fetch_sub(1, Ordering::SeqCst);
            state.last_activity.store(crate::js::now_ms(), Ordering::Relaxed);
            match r {
                Ok(Ok(made)) if !made.is_empty() => eprintln!("[thinktank] capture: {} queued to confirm in {}ms", made.join(", "), t0.elapsed().as_millis()),
                Ok(Ok(_)) => {}
                Ok(Err(e)) => eprintln!("[thinktank] capture failed: {e}"),
                Err(_) => eprintln!("[thinktank] capture panicked"),
            }
        }
    }
}

fn housekeeping(state: Arc<State>) {
    let idle_secs: i64 = std::env::var("THINKTANK_IDLE_EXIT_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(1800);
    let stamp = exe_stamp();
    let mut last_audit = Instant::now() - Duration::from_secs(3600);
    let mut last_ingest = Instant::now();
    loop {
        std::thread::sleep(Duration::from_secs(5));
        let idle = state.busy.load(Ordering::SeqCst) == 0;
        // A new binary was installed: exit when idle; clients restart us.
        if idle && exe_stamp() != stamp {
            eprintln!("[thinktank] binary changed; exiting so the new one starts");
            std::process::exit(0);
        }
        let quiet_ms = crate::js::now_ms() - state.last_activity.load(Ordering::Relaxed);
        if idle_secs > 0 && state.clients.load(Ordering::SeqCst) == 0 && quiet_ms > idle_secs * 1000 {
            eprintln!("[thinktank] no clients for {idle_secs}s; exiting");
            std::process::exit(0);
        }
        if last_audit.elapsed() > Duration::from_secs(600) {
            last_audit = Instant::now();
            let _jobs = ledger::JOBS.lock().unwrap_or_else(|p| p.into_inner());
            match ledger::audit_tick(&mut state.brain.store()) {
                Ok(n) if n > 0 => eprintln!("[thinktank] self-audit flagged {n} item(s)"),
                Ok(_) => {}
                Err(e) => eprintln!("[thinktank] self-audit failed: {e}"),
            }
        }
        if idle {
            backfill_step(&state.brain, 32);
            crate::items::embed_missing(&state.brain, 32);
        }
        // Opt-in transcript ingest (tt_meta.ingest_auto = 1), every 5 minutes.
        if idle && last_ingest.elapsed() > Duration::from_secs(300) {
            last_ingest = Instant::now();
            let on = ledger::meta_get(&state.brain.store().conn, "ingest_auto").as_deref() == Some("1");
            if on {
                let files = crate::ingest::discover();
                match crate::ingest::run(&state.brain, &files, None, usize::MAX) {
                    Ok(r) if r.files > 0 => eprintln!("[thinktank] ingest: {}", serde_json::to_string(&r).unwrap_or_default()),
                    Ok(_) => {}
                    Err(e) => eprintln!("[thinktank] ingest failed: {e}"),
                }
            }
        }
    }
}

/// Embed a few rows that lack a vector in an installed model's index.
pub fn backfill_step(brain: &Brain, n: i64) -> usize {
    let mut done = 0;
    let mut spaces = vec![];
    if brain.compat_v1() || brain.primary() == Space::MiniLm {
        spaces.push(Space::MiniLm);
    }
    // The new model's backfill is real CPU (18k rows is about 10 minutes of
    // a core), so it runs only when that model is the search model or
    // tt_meta.vec2_backfill = 1, never just because the files are installed.
    let wanted = brain.primary() == Space::Leaf
        || ledger::meta_get(&brain.store().conn, "vec2_backfill").as_deref() == Some("1");
    if wanted && brain.leaf_available() && brain.forced != Some(Space::MiniLm) {
        spaces.push(Space::Leaf);
    }
    for space in spaces {
        let rows = match brain.store().missing_vectors(space, n) {
            Ok(r) => r,
            Err(_) => continue,
        };
        for (id, text) in rows {
            let Ok(v) = brain.embed_doc(space, &text) else { break };
            let _jobs = ledger::JOBS.lock().unwrap_or_else(|p| p.into_inner());
            if brain.store().put_vector(space, id, &v).is_ok() {
                done += 1;
            }
        }
    }
    done
}
