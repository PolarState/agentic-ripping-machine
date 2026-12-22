//! Command hooks: run a program of the user's on any notification event. (`[[hooks]]`, docs/hooks.md)
//!
//!   disc-ripper hooks run CAPTURE [EVENT]   run the hooks again for a capture's last EVENT (default filed)
//!   disc-ripper config check                checks each hook's program exists and is executable
//!
//! Each hook is `{ events, command, timeout_s }`. `command` is run directly (no shell) with the event on stdin as
//! the same JSON the webhook target sends, plus environment variables for scripts that do not parse JSON (see
//! `env`). A relative program path is taken from the settings file's folder (/config), which is also the working
//! directory; a bare name not found there is looked up on PATH.
//!
//! `notify::send` hands each event to `dispatch`, which queues it for one hook thread: hooks run after the event,
//! one at a time, in the order of the settings and of the events, so they never hold up capture, eject or the
//! processing queue. Each run (exit code, signal, duration, timed out, the tail of stderr and stdout) is written to
//! <runs>/<capture>/hooks.json (<runs>/hooks.json for an event with no capture) and logged to stderr and
//! <runs>/notify.log. A run that exits non-zero, is killed or does not start sends a `hook_failed` notification
//! (except for a hook run on hook_failed itself) and marks the capture `keep_image`: retention keeps its image
//! until `disc-ripper hooks run` succeeds. While an event's hooks are still queued (`pending` in hooks.json),
//! retention keeps the image too; when the hooks of a `filed` event succeed, retention's after-filing step runs
//! again. A hook still running at its `timeout_s` gets SIGTERM, then SIGKILL 10 s later, sent to its whole process
//! group (a script and the rsync it started). Events still pending when the process stopped are queued again when
//! `watch` starts; `disc-ripper process` waits for its hooks before it exits.

use crate::config::{self, Hook};
use crate::notify::{self, Event, Kind};
use crate::util;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const FILE: &str = "hooks.json";
/// Characters of stderr (and stdout) kept per run.
const TAIL: usize = 2000;
/// Runs kept in one hooks.json.
const KEEP_RUNS: usize = 200;
/// After SIGTERM at the time limit, how long before SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(10);
/// How long to keep trying to start a program that is open for writing (ETXTBSY).
const BUSY_WAIT: Duration = Duration::from_secs(2);

/// The folders a hook is told about, and the one relative programs are taken from.
#[derive(Debug, Clone)]
pub struct Ctx {
    pub images: PathBuf,
    pub runs: PathBuf,
    pub staging: PathBuf,
    /// The library root filing writes into (paths.library_out, else paths.library).
    pub library: PathBuf,
    pub config_dir: PathBuf,
}

impl Ctx {
    pub fn configured() -> Ctx {
        let c = config::get();
        let p = &c.paths;
        Ctx { images: p.images.clone(), runs: p.runs.clone(), staging: p.staging.clone(), library: c.library_out().clone(), config_dir: config_dir() }
    }
}

/// The settings file's folder (/config).
pub fn config_dir() -> PathBuf {
    config::path().parent().filter(|p| !p.as_os_str().is_empty()).map(Path::to_path_buf).unwrap_or_else(|| ".".into())
}

/// Whether `h` runs on `event`: named in `events`, or `events` empty and the event is not hook_failed (a hook
/// that fails on every event would otherwise feed itself).
pub fn wants(h: &Hook, event: &str) -> bool {
    if h.events.is_empty() { event != Kind::HookFailed.as_str() } else { h.events.iter().any(|e| e == event) }
}

/// The program `cmd0` names: an absolute path as it is; a relative path, or a name of a file in `config_dir`,
/// inside `config_dir`; any other bare name from PATH (unchanged when not found, so the error names it).
pub fn program(cmd0: &str, config_dir: &Path) -> PathBuf {
    let p = Path::new(cmd0);
    if p.is_absolute() {
        return p.into();
    }
    let local = config_dir.join(p);
    if cmd0.contains('/') || local.is_file() {
        return local;
    }
    for d in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let c = d.join(p);
        if c.is_file() {
            return c;
        }
    }
    p.into()
}

fn text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The library files a `filed` plan's `done` list wrote (moves and split parts; discards are not files).
pub fn filed_paths(done: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for d in done.as_array().into_iter().flatten() {
        if let Some(to) = d.get("to").and_then(Value::as_str) {
            out.push(to.to_string());
        }
        for part in d.get("into").and_then(Value::as_array).into_iter().flatten() {
            match part {
                Value::String(s) => out.push(s.clone()),
                p => {
                    if let Some(s) = p.get("dst").and_then(Value::as_str) {
                        out.push(s.to_string())
                    }
                }
            }
        }
    }
    out
}

/// The environment a hook gets besides its own: DR_EVENT, DR_CAPTURE, DR_IMAGE_DIR, DR_RUN_DIR, DR_STAGING_DIR
/// (the capture's folders; empty with no capture), DR_TITLE, DR_YEAR, DR_KIND (movie or series), DR_SEASON (from
/// the identity), DR_LIBRARY (the library root), DR_FOLDER (the library folder, relative to it), DR_FILED_PATHS
/// (library files, full paths, one per line),
/// DR_HOLD_KINDS (comma-separated), DR_DEVICE, DR_TEXT (the one-line summary), DR_TIME. Unknown values are empty.
pub fn env(ev: &Value, ctx: &Ctx) -> Vec<(String, String)> {
    let s = |k: &str| text(&ev[k]);
    let cap = s("capture");
    let under = |root: &Path| if cap.is_empty() { String::new() } else { root.join(&cap).display().to_string() };
    let run_dir = if ev["run_dir"].is_string() { s("run_dir") } else { under(&ctx.runs) };
    let id = &ev["identity"];
    let season = match &id["season"] {
        Value::Number(n) if n.as_i64() == Some(0) => String::new(),
        v => text(v),
    };
    let lines = |k: &str, sep: &str, f: &dyn Fn(&Value) -> String| {
        ev[k].as_array().into_iter().flatten().map(f).filter(|x| !x.is_empty()).collect::<Vec<_>>().join(sep)
    };
    [
        ("DR_EVENT", s("event")),
        ("DR_CAPTURE", cap.clone()),
        ("DR_IMAGE_DIR", under(&ctx.images)),
        ("DR_RUN_DIR", run_dir),
        ("DR_STAGING_DIR", under(&ctx.staging)),
        ("DR_TITLE", text(&id["title"])),
        ("DR_YEAR", text(&id["year"])),
        ("DR_KIND", text(&id["kind"])),
        ("DR_SEASON", season),
        ("DR_LIBRARY", ctx.library.display().to_string()),
        ("DR_FOLDER", s("folder")),
        ("DR_FILED_PATHS", lines("filed_paths", "\n", &text)),
        ("DR_HOLD_KINDS", lines("holds", ",", &|h| text(&h["kind"]))),
        ("DR_DEVICE", s("device")),
        ("DR_TEXT", s("text")),
        ("DR_TIME", s("time")),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

/// Read a pipe to its end, keeping only the last 64 KiB.
fn drain_tail(mut r: impl Read + Send + 'static) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut keep: Vec<u8> = Vec::new();
        let mut buf = [0u8; 8192];
        while let Ok(n) = r.read(&mut buf) {
            if n == 0 {
                break;
            }
            keep.extend_from_slice(&buf[..n]);
            if keep.len() > 65536 {
                keep.drain(..keep.len() - 65536);
            }
        }
        tx.send(keep).ok();
    });
    rx
}

fn kill_group(pid: u32, sig: i32) {
    // SAFETY: kill(2) with a negative pid signals the process group the child leads (process_group(0)).
    unsafe {
        libc::kill(-(pid as i32), sig);
    }
}

/// Start `cmd`, trying again for up to BUSY_WAIT while its program is open for writing: a script being saved, or
/// just written by this process while another thread's fork still holds a copy of the descriptor until it execs.
fn spawn(cmd: &mut Command) -> std::io::Result<Child> {
    let t = Instant::now();
    loop {
        match cmd.spawn() {
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && t.elapsed() < BUSY_WAIT => std::thread::sleep(Duration::from_millis(10)),
            r => return r,
        }
    }
}

/// Run one hook on one event (JSON); the record of the run.
pub fn run_hook(h: &Hook, ev: &Value, ctx: &Ctx) -> Value {
    let t0 = Instant::now();
    let mut rec = json!({"event": ev["event"], "command": h.command, "started": util::now()});
    let Some(first) = h.command.first().filter(|c| !c.is_empty()) else {
        rec["ok"] = json!(false);
        rec["error"] = json!("empty command");
        rec["duration_s"] = json!(0.0);
        return rec;
    };
    let prog = program(first, &ctx.config_dir);
    let mut cmd = Command::new(&prog);
    cmd.args(&h.command[1..])
        .current_dir(&ctx.config_dir)
        .envs(env(ev, ctx))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = match spawn(&mut cmd) {
        Ok(c) => c,
        Err(e) => {
            rec["ok"] = json!(false);
            rec["error"] = json!(format!("could not start {}: {e}", prog.display()));
            rec["duration_s"] = json!(round(t0.elapsed().as_secs_f64()));
            return rec;
        }
    };
    let pid = child.id();
    let body = serde_json::to_vec(ev).unwrap_or_default();
    let mut stdin = child.stdin.take().unwrap();
    // A hook that never reads stdin must not block us: write on a thread, ignore a closed pipe.
    std::thread::spawn(move || {
        stdin.write_all(&body).ok();
    });
    let out = drain_tail(child.stdout.take().unwrap());
    let err = drain_tail(child.stderr.take().unwrap());
    let limit = Duration::from_secs(h.timeout_s.max(1));
    let mut timed_out = false;
    let mut termed: Option<Instant> = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st),
            Ok(None) => {}
            Err(e) => break Err(e),
        }
        if termed.is_none() && t0.elapsed() > limit {
            timed_out = true;
            kill_group(pid, libc::SIGTERM);
            termed = Some(Instant::now());
        }
        if termed.is_some_and(|t| t.elapsed() > KILL_GRACE) {
            kill_group(pid, libc::SIGKILL);
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // Something the hook left running in the background may hold the pipes open: give it a moment, then end it.
    let collect = |rx: std::sync::mpsc::Receiver<Vec<u8>>| {
        rx.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|_| {
            kill_group(pid, libc::SIGKILL);
            rx.recv_timeout(Duration::from_secs(5)).unwrap_or_default()
        })
    };
    let stdout = util::lossy(&collect(out));
    let stderr = util::lossy(&collect(err));
    rec["duration_s"] = json!(round(t0.elapsed().as_secs_f64()));
    match status {
        Ok(st) => {
            rec["exit_code"] = json!(st.code());
            if let Some(sig) = st.signal() {
                rec["signal"] = json!(sig);
            }
            rec["timed_out"] = json!(timed_out);
            rec["ok"] = json!(st.success() && !timed_out);
        }
        Err(e) => {
            rec["ok"] = json!(false);
            rec["error"] = json!(format!("waiting for {}: {e}", prog.display()));
        }
    }
    rec["stderr_tail"] = json!(util::tail(stderr.trim_end(), TAIL));
    rec["stdout_tail"] = json!(util::tail(stdout.trim_end(), TAIL));
    rec
}

fn round(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// Why a run failed, in a few words.
pub fn failure(rec: &Value) -> String {
    if let Some(e) = rec.get("error").and_then(Value::as_str) {
        return e.to_string();
    }
    let mut why = if rec["timed_out"] == true {
        format!("timed out after {} s", rec["duration_s"])
    } else if let Some(sig) = rec.get("signal") {
        format!("killed by signal {sig}")
    } else {
        format!("exit code {}", text(&rec["exit_code"]))
    };
    if let Some(last) = rec["stderr_tail"].as_str().and_then(|s| s.lines().rev().find(|l| !l.trim().is_empty())) {
        why.push_str(&format!(": {}", util::tail(last.trim(), 300)));
    }
    why
}

static FILE_LOCK: Mutex<()> = Mutex::new(());

fn file_for(runs: &Path, capture: Option<&str>) -> PathBuf {
    match capture.filter(|c| !c.is_empty()) {
        Some(c) => runs.join(c).join(FILE),
        None => runs.join(FILE),
    }
}

pub fn read(runs: &Path, capture: Option<&str>) -> Value {
    std::fs::read_to_string(file_for(runs, capture)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}))
}

/// Read, change and write back a hooks.json (one writer at a time in this process); `keep_image` is worked out
/// again from the runs: the last run of any (event, command) failed.
fn update(runs: &Path, capture: Option<&str>, f: impl FnOnce(&mut Value)) {
    let _g = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = file_for(runs, capture);
    let mut v = read(runs, capture);
    if !v.is_object() {
        v = json!({});
    }
    f(&mut v);
    if let Some(r) = v.get_mut("runs").and_then(Value::as_array_mut)
        && r.len() > KEEP_RUNS
    {
        let n = r.len() - KEEP_RUNS;
        r.drain(..n);
    }
    let mut last: Vec<(String, String, bool)> = Vec::new();
    for r in v["runs"].as_array().into_iter().flatten() {
        let key = (text(&r["event"]), r["command"].to_string());
        last.retain(|(e, c, _)| (e, c) != (&key.0, &key.1));
        last.push((key.0, key.1, r["ok"] == true));
    }
    let mut failed: Vec<&String> = last.iter().filter(|(_, _, ok)| !ok).map(|(e, _, _)| e).collect();
    failed.dedup();
    v["keep_image"] = json!(!failed.is_empty());
    v["failed_events"] = json!(failed);
    let res = path.parent().map(std::fs::create_dir_all).unwrap_or(Ok(())).and_then(|_| {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(&v).unwrap_or_default())?;
        std::fs::rename(&tmp, &path)
    });
    if let Err(e) = res {
        eprintln!("hooks: could not write {}: {e}", path.display());
    }
}

/// Run every hook that wants `ev`, in order, and record the runs (and drop pending entry `pending_id`, if any) in
/// hooks.json. Returns the runs.
pub fn run_event(hooks: &[Hook], ev: &Value, ctx: &Ctx, pending_id: Option<&str>) -> Vec<Value> {
    let event = text(&ev["event"]);
    let capture = ev["capture"].as_str().map(String::from);
    let mut recs = Vec::new();
    for h in hooks.iter().filter(|h| wants(h, &event)) {
        let rec = run_hook(h, ev, ctx);
        let at = capture.as_deref().map(|c| format!(" [{c}]")).unwrap_or_default();
        let what = if rec["ok"] == true { "ok".to_string() } else { format!("FAILED, {}", failure(&rec)) };
        notify::log_text(&format!("{} hook {event}{at}: {} {what} ({} s)", util::now(), h.command.join(" "), rec["duration_s"]));
        recs.push(rec);
    }
    let any = !recs.is_empty();
    if !any && pending_id.is_none() {
        return recs;
    }
    let stored = ev.clone();
    update(&ctx.runs, capture.as_deref(), |v| {
        if let Some(id) = pending_id
            && let Some(p) = v.get_mut("pending").and_then(Value::as_array_mut)
        {
            p.retain(|e| e["id"] != id);
        }
        if any {
            if !v["runs"].is_array() {
                v["runs"] = json!([]);
            }
            v["runs"].as_array_mut().unwrap().extend(recs.iter().cloned());
            if !v["events"].is_object() {
                v["events"] = json!({});
            }
            v["events"][&event] = stored;
        }
    });
    recs
}

/// Why retention must keep the capture's image for its hooks, if it must: hooks still pending, or a hook's last
/// run failed.
pub fn keeps_image(runs: &Path, capture: &str) -> Option<String> {
    let v = read(runs, Some(capture));
    let pending = v["pending"].as_array().map_or(0, Vec::len);
    if pending > 0 {
        return Some(format!("command hooks still to run for {pending} event(s) (hooks.json)"));
    }
    if v["keep_image"] == true {
        let events: Vec<String> = v["failed_events"].as_array().into_iter().flatten().map(text).collect();
        let rerun: Vec<String> = events
            .iter()
            .map(|e| if e == "filed" { format!("`disc-ripper hooks run {capture}`") } else { format!("`disc-ripper hooks run {capture} {e}`") })
            .collect();
        let rerun = if rerun.is_empty() { format!("`disc-ripper hooks run {capture}`") } else { rerun.join(", ") };
        return Some(format!("a command hook failed (hooks.json); fix it, then {rerun}"));
    }
    None
}

// ---------------------------------------------------------------- the hook thread

struct Item {
    id: String,
    ev: Value,
    /// The runs folder its pending entry was written in.
    runs: PathBuf,
}

#[derive(Default)]
struct Queue {
    items: VecDeque<Item>,
    busy: bool,
}

static QUEUE: OnceLock<(Mutex<Queue>, Condvar)> = OnceLock::new();
static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn queue() -> &'static (Mutex<Queue>, Condvar) {
    QUEUE.get_or_init(|| {
        std::thread::spawn(worker);
        (Mutex::new(Queue::default()), Condvar::new())
    })
}

/// Queue `ev` for the hooks that want it (nothing when none does). Called by notify::send.
pub fn dispatch(ev: &Event) {
    let hooks = &config::get().hooks;
    if !hooks.iter().any(|h| wants(h, ev.event.as_str())) {
        return;
    }
    match serde_json::to_value(ev) {
        Ok(v) => enqueue(&config::get().paths.runs, v),
        Err(e) => eprintln!("hooks: {e}"),
    }
}

/// Record `ev` as pending in its hooks.json and hand it to the hook thread.
fn enqueue(runs: &Path, ev: Value) {
    let id = format!("{}-{}-{}", std::process::id(), util::now(), SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let entry = json!({"id": id, "queued": util::now(), "event": ev});
    update(runs, ev["capture"].as_str(), |v| {
        if !v["pending"].is_array() {
            v["pending"] = json!([]);
        }
        v["pending"].as_array_mut().unwrap().push(entry);
    });
    let (m, cv) = queue();
    m.lock().unwrap_or_else(|e| e.into_inner()).items.push_back(Item { id, ev, runs: runs.to_path_buf() });
    cv.notify_all();
}

fn worker() {
    let (m, cv) = queue();
    loop {
        let item = {
            let mut q = m.lock().unwrap_or_else(|e| e.into_inner());
            while q.items.is_empty() {
                q = cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
            q.busy = true;
            q.items.pop_front().unwrap()
        };
        handle(&item);
        let mut q = m.lock().unwrap_or_else(|e| e.into_inner());
        q.busy = false;
        cv.notify_all();
    }
}

/// Run one queued event's hooks; a failure is a hook_failed notification; a filed event whose hooks all
/// succeeded gets retention's after-filing step (it was held back while they were pending).
fn handle(item: &Item) {
    let ctx = Ctx { runs: item.runs.clone(), ..Ctx::configured() };
    let recs = run_event(&config::get().hooks, &item.ev, &ctx, Some(&item.id));
    after(&item.ev, &recs);
}

fn after(ev: &Value, recs: &[Value]) {
    let event = text(&ev["event"]);
    let capture = ev["capture"].as_str();
    if event != Kind::HookFailed.as_str() {
        for r in recs.iter().filter(|r| r["ok"] != true) {
            let cmd = r["command"].as_array().into_iter().flatten().map(text).collect::<Vec<_>>().join(" ");
            let on = capture.map(|c| format!(" for {c}")).unwrap_or_default();
            let images = &config::get().paths.images;
            let keep = match capture {
                Some(c) if images.join(c).is_dir() => {
                    let ev_arg = if event == "filed" { String::new() } else { format!(" {event}") };
                    format!(" Retention keeps the image until `disc-ripper hooks run {c}{ev_arg}` succeeds.")
                }
                _ => String::new(),
            };
            let mut n = Event::new(Kind::HookFailed, format!("Hook `{cmd}` failed on {event}{on}: {}.{keep}", failure(r)));
            n.capture = capture.map(String::from);
            n.device = ev["device"].as_str().map(String::from);
            n.identity = ev["identity"].clone();
            n.run_dir = ev["run_dir"].as_str().map(String::from);
            notify::send(&n);
        }
    }
    if event == Kind::Filed.as_str()
        && let Some(c) = capture
        && recs.iter().all(|r| r["ok"] == true)
    {
        crate::retention::after_filing(c);
    }
}

/// Wait for the hook thread to finish everything queued (before a command like `process` exits).
pub fn wait() {
    let Some((m, cv)) = QUEUE.get() else { return };
    let mut q = m.lock().unwrap_or_else(|e| e.into_inner());
    while !q.items.is_empty() || q.busy {
        q = cv.wait(q).unwrap_or_else(|e| e.into_inner());
    }
}

/// At `watch` start: queue again every event still pending in a hooks.json (the process stopped before its hooks
/// ran or finished). Returns how many.
pub fn resume(runs: &Path) -> usize {
    let mut files: Vec<Option<String>> = vec![None];
    for e in std::fs::read_dir(runs).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if e.path().join(FILE).is_file() {
            files.push(Some(name));
        }
    }
    let mut n = 0;
    for cap in files {
        let mut events = Vec::new();
        update(runs, cap.as_deref(), |v| {
            if let Some(p) = v.get_mut("pending").and_then(Value::as_array_mut) {
                events = p.drain(..).map(|e| e["event"].clone()).collect();
            }
        });
        for ev in events.into_iter().filter(Value::is_object) {
            enqueue(runs, ev);
            n += 1;
        }
    }
    n
}

// ---------------------------------------------------------------- checks and the command line

/// What is wrong with hook number `i` (from 1), if anything: an empty command, a program that is missing, not a
/// file or not executable by this user, an unknown event name, a zero timeout.
pub fn check(h: &Hook, i: usize, config_dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let name = format!("hooks[{i}]");
    match h.command.first().filter(|c| !c.is_empty()) {
        None => out.push(format!("{name}: `command` is empty")),
        Some(c) => {
            let p = program(c, config_dir);
            match std::fs::metadata(&p) {
                Err(_) => out.push(format!("{name}: {} not found{}", p.display(), if p.is_absolute() { "" } else { " (not in the settings folder or on PATH)" })),
                Ok(m) if !m.is_file() => out.push(format!("{name}: {} is not a file", p.display())),
                Ok(_) => {
                    use std::os::unix::ffi::OsStrExt;
                    let cs = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap_or_default();
                    // SAFETY: access(2) on a NUL-terminated path.
                    if unsafe { libc::access(cs.as_ptr(), libc::X_OK) } != 0 {
                        out.push(format!("{name}: {} is not executable by this user (chmod +x)", p.display()));
                    }
                }
            }
        }
    }
    for e in &h.events {
        if !Kind::NAMES.contains(&e.as_str()) {
            out.push(format!("{name}: unknown event {e:?} (one of {})", Kind::NAMES.join(", ")));
        }
    }
    if h.timeout_s == 0 {
        out.push(format!("{name}: timeout_s is 0"));
    }
    out
}

pub fn cli(args: &[String]) -> anyhow::Result<()> {
    let (Some("run"), Some(capture)) = (args.first().map(String::as_str), args.get(1)) else {
        anyhow::bail!("usage: disc-ripper hooks run CAPTURE [EVENT]");
    };
    let event = args.get(2).map(String::as_str).unwrap_or("filed");
    let cfg = config::get();
    let ctx = Ctx::configured();
    let stored = read(&ctx.runs, Some(capture));
    let ev = stored["events"][event].clone();
    if !ev.is_object() {
        anyhow::bail!("no {event} event recorded for {capture} in {}", file_for(&ctx.runs, Some(capture)).display());
    }
    if !cfg.hooks.iter().any(|h| wants(h, event)) {
        anyhow::bail!("no hook runs on {event}");
    }
    let recs = run_event(&cfg.hooks, &ev, &ctx, None);
    println!("{}", serde_json::to_string_pretty(&recs)?);
    after(&ev, &recs);
    wait();
    if recs.iter().any(|r| r["ok"] != true) {
        anyhow::bail!("a hook failed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn ctx(d: &Path) -> Ctx {
        let c = Ctx { images: d.join("images"), runs: d.join("runs"), staging: d.join("staging"), library: d.join("lib"), config_dir: d.join("config") };
        for p in [&c.images, &c.runs, &c.staging, &c.config_dir] {
            std::fs::create_dir_all(p).unwrap();
        }
        c
    }

    fn script(c: &Ctx, name: &str, body: &str) -> String {
        let p = c.config_dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        name.to_string()
    }

    fn hook(cmd: &[&str], events: &[&str], timeout_s: u64) -> Hook {
        Hook { command: cmd.iter().map(|s| s.to_string()).collect(), events: events.iter().map(|s| s.to_string()).collect(), timeout_s }
    }

    fn filed() -> Value {
        let mut ev = Event::new(Kind::Filed, "Filed Heat (1995) into movies/Heat (1995).");
        ev.capture = Some("HEAT-20261220-0101".into());
        ev.identity = json!({"kind": "movie", "title": "Heat", "year": 1995, "season": null, "confidence": 0.95});
        ev.folder = Some("movies/Heat (1995)".into());
        ev.filed_paths = vec!["/lib/movies/Heat (1995)/Heat (1995).mkv".into(), "/lib/movies/Heat (1995)/extras/t02.mkv".into()];
        serde_json::to_value(&ev).unwrap()
    }

    /// The fake hook gets the webhook's JSON on stdin and the DR_* variables, in the settings folder.
    #[test]
    fn fake_hook_gets_event_and_env() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        let out = d.path().join("out");
        let s = script(&c, "rec.sh", &format!(
            "cat > {o}.json; pwd > {o}.pwd; env | grep '^DR_' | sort > {o}.env; printf '%s' \"$DR_FILED_PATHS\" > {o}.paths; echo done; echo warn >&2",
            o = out.display()
        ));
        let ev = filed();
        let recs = run_event(&[hook(&[&s], &["filed"], 60)], &ev, &c, None);
        assert_eq!(recs.len(), 1);
        let r = &recs[0];
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["exit_code"], 0);
        assert_eq!(r["stderr_tail"], "warn");
        assert_eq!(r["stdout_tail"], "done");
        let got: Value = serde_json::from_str(&std::fs::read_to_string(out.with_extension("json")).unwrap()).unwrap();
        assert_eq!(got, ev);
        assert_eq!(got["filed_paths"][1], "/lib/movies/Heat (1995)/extras/t02.mkv");
        assert_eq!(std::fs::read_to_string(out.with_extension("pwd")).unwrap().trim(), c.config_dir.display().to_string());
        let env = std::fs::read_to_string(out.with_extension("env")).unwrap();
        for want in [
            "DR_EVENT=filed".to_string(),
            "DR_CAPTURE=HEAT-20261220-0101".into(),
            format!("DR_IMAGE_DIR={}", c.images.join("HEAT-20261220-0101").display()),
            format!("DR_RUN_DIR={}", c.runs.join("HEAT-20261220-0101").display()),
            format!("DR_STAGING_DIR={}", c.staging.join("HEAT-20261220-0101").display()),
            "DR_TITLE=Heat".into(),
            "DR_YEAR=1995".into(),
            "DR_KIND=movie".into(),
            "DR_SEASON=".into(),
            "DR_FOLDER=movies/Heat (1995)".into(),
            format!("DR_LIBRARY={}", c.library.display()),
            "DR_HOLD_KINDS=".into(),
        ] {
            assert!(env.lines().any(|l| l == want), "{want} not in\n{env}");
        }
        assert_eq!(std::fs::read_to_string(out.with_extension("paths")).unwrap(), "/lib/movies/Heat (1995)/Heat (1995).mkv\n/lib/movies/Heat (1995)/extras/t02.mkv");
        // Recorded in the capture's hooks.json; a good run keeps nothing.
        let h = read(&c.runs, Some("HEAT-20261220-0101"));
        assert_eq!(h["runs"][0]["ok"], true);
        assert_eq!(h["events"]["filed"]["capture"], "HEAT-20261220-0101");
        assert_eq!(keeps_image(&c.runs, "HEAT-20261220-0101"), None);
    }

    #[test]
    fn failure_marks_the_capture_until_a_rerun_succeeds() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        let flag = d.path().join("broken");
        std::fs::write(&flag, "").unwrap();
        let s = script(&c, "maybe.sh", &format!("if [ -e {} ]; then echo 'rsync: connection refused' >&2; exit 12; fi", flag.display()));
        let hooks = [hook(&[&s], &[], 60)];
        let recs = run_event(&hooks, &filed(), &c, None);
        assert_eq!(recs[0]["ok"], false);
        assert_eq!(recs[0]["exit_code"], 12);
        assert_eq!(failure(&recs[0]), "exit code 12: rsync: connection refused");
        let why = keeps_image(&c.runs, "HEAT-20261220-0101").unwrap();
        assert!(why.contains("hook failed") && why.ends_with("`disc-ripper hooks run HEAT-20261220-0101`"), "{why}");
        std::fs::remove_file(&flag).unwrap();
        let recs = run_event(&hooks, &filed(), &c, None);
        assert_eq!(recs[0]["ok"], true);
        assert_eq!(keeps_image(&c.runs, "HEAT-20261220-0101"), None);
    }

    #[test]
    fn timeout_kills_the_whole_group() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        // The script's child (sleep) holds stdout open; both must go at the limit.
        let s = script(&c, "slow.sh", "trap '' TERM; sleep 30 & sleep 30; wait");
        let t = Instant::now();
        let mut h = hook(&[&s], &["filed"], 1);
        let rec = run_hook(&h, &filed(), &c);
        assert_eq!(rec["ok"], false);
        assert_eq!(rec["timed_out"], true);
        assert!(failure(&rec).starts_with("timed out after"), "{rec}");
        assert!(t.elapsed() < Duration::from_secs(20), "{:?}", t.elapsed());
        // A program that is not there.
        h.command = vec!["nope.sh".into()];
        let rec = run_hook(&h, &filed(), &c);
        assert_eq!(rec["ok"], false);
        assert!(rec["error"].as_str().unwrap().contains("could not start"), "{rec}");
    }

    /// A script still open for writing (ETXTBSY) is tried again until it is closed, and is an error if it never is.
    #[test]
    fn a_script_open_for_writing_is_tried_again() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        let s = script(&c, "busy.sh", "true");
        let h = hook(&[&s], &[], 60);
        let open = || std::fs::OpenOptions::new().append(true).open(c.config_dir.join(&s)).unwrap();
        let w = open();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(w);
        });
        let rec = run_hook(&h, &filed(), &c);
        t.join().unwrap();
        assert_eq!(rec["ok"], true, "{rec}");
        let _w = open();
        let rec = run_hook(&h, &filed(), &c);
        assert_eq!(rec["ok"], false);
        assert!(rec["error"].as_str().unwrap().contains("Text file busy"), "{rec}");
    }

    #[test]
    fn events_filter_and_hook_failed_only_when_named() {
        let all = hook(&["x"], &[], 1);
        assert!(wants(&all, "filed") && wants(&all, "capturing") && !wants(&all, "hook_failed"));
        let some = hook(&["x"], &["held", "hook_failed"], 1);
        assert!(wants(&some, "hook_failed") && !wants(&some, "filed"));
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        // Nothing wants it: nothing runs, nothing recorded.
        assert!(run_event(&[some], &filed(), &c, None).is_empty());
        assert!(!c.runs.join("HEAT-20261220-0101").join(FILE).exists());
    }

    #[test]
    fn pending_events_keep_the_image_and_resume() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        update(&c.runs, Some("HEAT-20261220-0101"), |v| v["pending"] = json!([{"id": "a", "event": filed()}]));
        assert!(keeps_image(&c.runs, "HEAT-20261220-0101").unwrap().contains("still to run"));
        // The worker drops the pending entry when it has run the hooks.
        let s = script(&c, "ok.sh", "true");
        run_event(&[hook(&[&s], &[], 60)], &filed(), &c, Some("a"));
        assert_eq!(keeps_image(&c.runs, "HEAT-20261220-0101"), None);
    }

    /// `watch` start: a pending event goes back on the queue and the hook thread clears it (no hooks are
    /// configured in tests, so nothing runs).
    #[test]
    fn resume_requeues_pending_events() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        update(&c.runs, Some("HEAT-20261220-0101"), |v| v["pending"] = json!([{"id": "old", "event": filed()}]));
        update(&c.runs, None, |v| v["pending"] = json!([{"id": "old2", "event": {"event": "resumed", "text": "x"}}]));
        assert_eq!(resume(&c.runs), 2);
        wait();
        assert_eq!(read(&c.runs, Some("HEAT-20261220-0101"))["pending"], json!([]));
        assert_eq!(read(&c.runs, None)["pending"], json!([]));
        assert_eq!(keeps_image(&c.runs, "HEAT-20261220-0101"), None);
    }

    #[test]
    fn program_paths_and_checks() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        assert_eq!(program("/bin/sh", &c.config_dir), PathBuf::from("/bin/sh"));
        assert_eq!(program("hooks/a.sh", &c.config_dir), c.config_dir.join("hooks/a.sh"));
        assert_eq!(program("sh", &c.config_dir).file_name().unwrap(), "sh");
        assert!(program("sh", &c.config_dir).is_absolute());
        let s = script(&c, "sh", "true");
        assert_eq!(program("sh", &c.config_dir), c.config_dir.join(&s), "a file in the settings folder comes first");
        assert!(check(&hook(&["sh"], &["filed"], 60), 1, &c.config_dir).is_empty());
        std::fs::write(c.config_dir.join("plain.sh"), "#!/bin/sh\n").unwrap();
        let p = check(&hook(&["plain.sh"], &["filed", "filled"], 0), 2, &c.config_dir);
        assert_eq!(p.len(), 3, "{p:?}");
        assert!(p[0].contains("not executable"));
        assert!(p[1].contains("unknown event \"filled\""));
        assert!(p[2].contains("timeout_s"));
        assert!(check(&hook(&["hooks/missing.sh"], &[], 60), 3, &c.config_dir)[0].contains("not found"));
        assert!(check(&hook(&[], &[], 60), 4, &c.config_dir)[0].contains("empty"));
        assert!(check(&hook(&["/tmp"], &[], 60), 5, &c.config_dir)[0].contains("not a file"));
    }

    #[test]
    fn filed_paths_from_done() {
        let done = json!([
            {"moved": "/s/a.mkv", "to": "/lib/a.mkv", "bytes": 1},
            {"split": "/s/b.mkv", "into": [{"dst": "/lib/b1.mkv"}, {"dst": "/lib/b2.mkv"}]},
            {"split": "/s/c.mkv", "into": ["/lib/c1.mkv"], "already": true},
            {"discarded": "/s/d.mkv", "why": "duplicate"}
        ]);
        assert_eq!(filed_paths(&done), ["/lib/a.mkv", "/lib/b1.mkv", "/lib/b2.mkv", "/lib/c1.mkv"]);
    }

    #[test]
    fn env_for_held_series_and_no_capture() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        let mut ev = Event::new(Kind::Held, "Held X");
        ev.capture = Some("X".into());
        ev.identity = json!({"kind": "series", "title": "Show", "year": 2000, "season": 2});
        ev.holds = vec![json!({"kind": "low_confidence"}), json!({"kind": "already_exists"})];
        let e: std::collections::HashMap<String, String> = env(&serde_json::to_value(&ev).unwrap(), &c).into_iter().collect();
        assert_eq!(e["DR_SEASON"], "2");
        assert_eq!(e["DR_KIND"], "series");
        assert_eq!(e["DR_HOLD_KINDS"], "low_confidence,already_exists");
        let mut ev = Event::new(Kind::Capturing, "Capturing");
        ev.device = Some("/dev/sr0".into());
        let e: std::collections::HashMap<String, String> = env(&serde_json::to_value(&ev).unwrap(), &c).into_iter().collect();
        assert_eq!(e["DR_CAPTURE"], "");
        assert_eq!(e["DR_IMAGE_DIR"], "");
        assert_eq!(e["DR_DEVICE"], "/dev/sr0");
    }
}
