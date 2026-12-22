//! The processing queue: `watch` captures and ejects at once, and every capture waits here to be identified,
//! ripped and filed in the background. (owner: ops worker)
//!
//!   disc-ripper queue [--all] [--json]   what is waiting and what each capture is doing, with times
//!   disc-ripper queue add CAPTURE [--reidentify]   queue a capture (again); a running `watch` picks it up;
//!                                        --reidentify sets its identification aside so it is identified again
//!
//! Each capture has one small file, <runs>/<capture>/queue.json, with its state: queued, finishing (Blu-ray
//! decrypt check), identifying, ripping, reviewing, filing, then done, held or failed. One pool of workers takes
//! queued captures in the order they were queued. `[agent] concurrency` limits how many agent sessions
//! (identify, review) run at once and `[rip] concurrency` how many MakeMKV runs (and decrypts), so one disc can
//! be identified while another rips. A stage waiting for its slot says so (`waiting`).
//!
//! When `watch` starts, every capture left queued or mid-stage (a restart, an update, a crash) is queued again
//! in its old place and one notification names them. The stages pick up where they stopped: identify runs
//! unless identify.json exists and is still good (identify::stale), rip unless staging/<capture>/rip.json
//! exists (both are written last), filing skips moves already made. A capture interrupted three times is failed instead of retried forever.

use crate::util;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Queued,
    Finishing,
    Identifying,
    Ripping,
    Reviewing,
    Filing,
    Done,
    Held,
    Failed,
}

impl State {
    /// Waiting or being worked on (not done, held or failed).
    pub fn active(self) -> bool {
        !matches!(self, State::Done | State::Held | State::Failed)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            State::Queued => "queued",
            State::Finishing => "finishing",
            State::Identifying => "identifying",
            State::Ripping => "ripping",
            State::Reviewing => "reviewing",
            State::Filing => "filing",
            State::Done => "done",
            State::Held => "held",
            State::Failed => "failed",
        }
    }
}

/// One stage change: when, which state, and whether it was still waiting for its slot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Step {
    pub state: State,
    pub at: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waiting: bool,
}

/// <runs>/<capture>/queue.json.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub capture: String,
    pub state: State,
    /// Waiting for an agent or rip slot (the state names the stage it waits to start).
    #[serde(default)]
    pub waiting: bool,
    /// Queue order: nanoseconds since the epoch when queued.
    pub seq: u64,
    pub queued: String,
    /// When the current state began.
    pub since: String,
    #[serde(default)]
    pub started: Option<String>,
    #[serde(default)]
    pub finished: Option<String>,
    /// Run capture::finish first (the Blu-ray decrypt check; nothing for a DVD).
    #[serde(default)]
    pub finish: bool,
    /// How often a restart found it mid-stage and queued it again.
    #[serde(default)]
    pub resumed: u32,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub history: Vec<Step>,
}

const FILE: &str = "queue.json";
/// A capture found mid-stage this many times is failed rather than queued again (it may be what crashes).
const MAX_RESUMES: u32 = 3;

pub fn entry_path(runs: &Path, capture: &str) -> PathBuf {
    runs.join(capture).join(FILE)
}

pub fn read(runs: &Path, capture: &str) -> Option<Entry> {
    serde_json::from_str(&std::fs::read_to_string(entry_path(runs, capture)).ok()?).ok()
}

/// Write via a temporary file and rename, so a crash never leaves half a queue.json.
fn write(runs: &Path, e: &Entry) -> anyhow::Result<()> {
    let p = entry_path(runs, &e.capture);
    std::fs::create_dir_all(p.parent().unwrap())?;
    let tmp = p.with_file_name(format!(".{FILE}.tmp"));
    std::fs::write(&tmp, serde_json::to_string_pretty(e)?)?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

/// Every queue entry under `runs`, in queue order.
pub fn list(runs: &Path) -> Vec<Entry> {
    let mut out: Vec<Entry> = std::fs::read_dir(runs)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|d| read(runs, &d.file_name().to_string_lossy()))
        .collect();
    out.sort_by_key(|e| e.seq);
    out
}

// ---------------------------------------------------------------- slots

/// A counting semaphore that serves the oldest capture first: `acquire(seq)` blocks until a slot is free and no
/// waiter with a smaller queue number is ahead, and holds the slot until the permit is dropped.
pub struct Semaphore {
    st: Mutex<(usize, std::collections::BTreeSet<u64>)>,
    cv: Condvar,
}

pub struct Permit<'a>(&'a Semaphore);

impl Semaphore {
    pub fn new(n: usize) -> Semaphore {
        Semaphore { st: Mutex::new((n.max(1), Default::default())), cv: Condvar::new() }
    }
    /// Get in line (see `Ctx::slot`).
    fn join(&self, seq: u64) {
        self.st.lock().unwrap().1.insert(seq);
    }
    /// Wait in line until a slot is free and this is the oldest waiter.
    fn wait(&self, seq: u64) -> Permit<'_> {
        let mut g = self.st.lock().unwrap();
        g.1.insert(seq);
        while g.0 == 0 || g.1.first() != Some(&seq) {
            g = self.cv.wait(g).unwrap();
        }
        g.1.remove(&seq);
        g.0 -= 1;
        drop(g);
        // The next oldest waiter may take another free slot.
        self.cv.notify_all();
        Permit(self)
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.st.lock().unwrap().0 += 1;
        self.0.cv.notify_all();
    }
}

/// The agent and rip limits ([agent] concurrency, [rip] concurrency), and the start gate: captures taken by
/// the workers get in line for their first slot in queue order, even if a younger one's worker is quicker.
pub struct Slots {
    pub agent: Semaphore,
    pub rip: Semaphore,
    pub n_agent: usize,
    pub n_rip: usize,
    gate: Mutex<std::collections::BTreeSet<u64>>,
    gate_cv: Condvar,
}

impl Slots {
    pub fn new(agent: usize, rip: usize) -> Slots {
        Slots {
            agent: Semaphore::new(agent),
            rip: Semaphore::new(rip),
            n_agent: agent.max(1),
            n_rip: rip.max(1),
            gate: Mutex::new(Default::default()),
            gate_cv: Condvar::new(),
        }
    }
    /// A worker took this capture (called in queue order).
    fn admit(&self, seq: u64) {
        self.gate.lock().unwrap().insert(seq);
    }
    /// The capture is in line for a slot, needs none, or is finished: younger ones may go.
    fn pass(&self, seq: u64) {
        if self.gate.lock().unwrap().remove(&seq) {
            self.gate_cv.notify_all();
        }
    }
    /// Wait while an older taken capture has not yet got in line.
    fn wait_turn(&self, seq: u64) {
        let mut g = self.gate.lock().unwrap();
        while g.first().is_some_and(|&f| f < seq) {
            g = self.gate_cv.wait(g).unwrap();
        }
    }
}

/// What a stage runs with: the slots, and where to report the state.
pub struct Ctx<'a> {
    pub slots: &'a Slots,
    /// The capture's queue number: older captures get slots first.
    pub seq: u64,
    pub report: &'a (dyn Fn(State, bool) + Sync),
}

impl Ctx<'_> {
    /// Run `f` as stage `st` holding a slot of `sem`.
    fn slot<T>(&self, sem: &Semaphore, st: State, f: impl FnOnce() -> T) -> T {
        (self.report)(st, true);
        self.slots.wait_turn(self.seq);
        sem.join(self.seq);
        self.slots.pass(self.seq);
        let _p = sem.wait(self.seq);
        (self.report)(st, false);
        f()
    }
    /// Run `f` as stage `st` holding an agent slot.
    pub fn agent<T>(&self, st: State, f: impl FnOnce() -> T) -> T {
        self.slot(&self.slots.agent, st, f)
    }
    /// Run `f` as stage `st` holding a rip slot.
    pub fn rip<T>(&self, st: State, f: impl FnOnce() -> T) -> T {
        self.slot(&self.slots.rip, st, f)
    }
    /// A stage that needs no slot.
    pub fn stage(&self, st: State) {
        self.slots.pass(self.seq);
        (self.report)(st, false);
    }
}

// ---------------------------------------------------------------- the queue

pub enum Outcome {
    Done,
    Held,
}

/// Processes one capture (pipeline::process in `watch`, fakes in tests).
pub type Processor = Arc<dyn Fn(&Entry, &Ctx) -> anyhow::Result<Outcome> + Send + Sync>;
/// Told when a capture fails (`watch`: a notification).
pub type OnFail = Arc<dyn Fn(&str, &str) + Send + Sync>;

pub struct Queue {
    runs: PathBuf,
    slots: Slots,
    process: Processor,
    on_fail: OnFail,
    /// Captures a worker has taken (in this process).
    taken: Mutex<HashSet<String>>,
    wake: Condvar,
    last_seq: Mutex<u64>,
}

impl Queue {
    pub fn new(runs: &Path, agent: usize, rip: usize, process: Processor, on_fail: OnFail) -> Arc<Queue> {
        Arc::new(Queue {
            runs: runs.to_path_buf(),
            slots: Slots::new(agent, rip),
            process,
            on_fail,
            taken: Mutex::new(HashSet::new()),
            wake: Condvar::new(),
            last_seq: Mutex::new(0),
        })
    }

    /// Start the workers: one per agent slot and per rip slot, so every slot can be busy at once, and one more
    /// so the agent keeps working while an identified disc waits for the rip slot.
    pub fn start(self: &Arc<Self>) {
        for _ in 0..self.slots.n_agent + self.slots.n_rip + 1 {
            let q = Arc::clone(self);
            std::thread::spawn(move || q.work());
        }
    }

    fn next_seq(&self) -> u64 {
        let mut last = self.last_seq.lock().unwrap();
        let now = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0) as u64;
        *last = now.max(*last + 1);
        *last
    }

    /// Queue a capture: write its entry and wake a worker. Never waits for processing. A capture already queued
    /// or in progress is left where it is.
    pub fn enqueue(&self, capture: &str, finish: bool) -> anyhow::Result<()> {
        let e = enqueue_in(&self.runs, capture, finish, self.next_seq())?;
        if e.is_some() {
            // Holding `taken`, so a worker that listed the entries just before this one was written is already
            // waiting (and hears this) instead of about to wait out its 5 s.
            let _taken = self.taken.lock().unwrap();
            self.wake.notify_all();
        }
        Ok(())
    }

    /// At start: queue again every capture left queued or mid-stage, in its old place. Returns their names
    /// (with the state each was in); those interrupted too often are failed instead.
    pub fn resume(&self) -> Vec<(String, State)> {
        let mut out = Vec::new();
        for mut e in list(&self.runs).into_iter().filter(|e| e.state.active()) {
            let was = e.state;
            if was != State::Queued {
                e.resumed += 1;
                if e.resumed >= MAX_RESUMES {
                    let why = format!("interrupted {} times (last while {}); not retried", e.resumed, was.as_str());
                    set(&self.runs, &mut e, State::Failed, false);
                    e.error = Some(why.clone());
                    e.finished = Some(util::now());
                    write(&self.runs, &e).ok();
                    (self.on_fail)(&e.capture, &why);
                    continue;
                }
                set(&self.runs, &mut e, State::Queued, false);
            }
            out.push((e.capture.clone(), was));
        }
        self.wake.notify_all();
        out
    }

    /// The oldest queued capture no worker has taken.
    fn take(&self) -> Entry {
        let mut taken = self.taken.lock().unwrap();
        loop {
            if let Some(e) = list(&self.runs).into_iter().find(|e| e.state == State::Queued && !taken.contains(&e.capture)) {
                taken.insert(e.capture.clone());
                self.slots.admit(e.seq);
                return e;
            }
            // Also look every few seconds: `disc-ripper queue add` from another process writes only the file.
            taken = self.wake.wait_timeout(taken, Duration::from_secs(5)).unwrap().0;
        }
    }

    fn work(self: Arc<Self>) {
        loop {
            let e = self.take();
            self.run_one(e);
        }
    }

    fn run_one(&self, mut e: Entry) {
        let name = e.capture.clone();
        e.started = Some(util::now());
        e.error = None;
        write(&self.runs, &e).ok();
        let cur = Mutex::new(e.clone());
        let report = |st: State, waiting: bool| {
            let mut c = cur.lock().unwrap();
            set(&self.runs, &mut c, st, waiting);
        };
        let ctx = Ctx { slots: &self.slots, seq: e.seq, report: &report };
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.process)(&e, &ctx)));
        let mut c = cur.into_inner().unwrap();
        let (st, err) = match res {
            Ok(Ok(Outcome::Done)) => (State::Done, None),
            Ok(Ok(Outcome::Held)) => (State::Held, None),
            Ok(Err(err)) => (State::Failed, Some(format!("{err:#}"))),
            Err(_) => (State::Failed, Some("it panicked (see the log)".to_string())),
        };
        c.error = err.clone();
        c.finished = Some(util::now());
        set(&self.runs, &mut c, st, false);
        if let Some(err) = err {
            (self.on_fail)(&name, &err);
        }
        self.slots.pass(c.seq);
        self.taken.lock().unwrap().remove(&name);
        self.wake.notify_all();
    }
}

/// Change an entry's state, record the step, write it.
fn set(runs: &Path, e: &mut Entry, st: State, waiting: bool) {
    if e.state == st && e.waiting == waiting {
        return;
    }
    let now = util::now();
    e.state = st;
    e.waiting = waiting;
    e.since = now.clone();
    e.history.push(Step { state: st, at: now, waiting });
    if let Err(err) = write(runs, e) {
        eprintln!("queue: could not write {}: {err:#}", entry_path(runs, &e.capture).display());
    }
}

/// Write a new queued entry unless the capture is already active. The new entry, or None if it was active.
fn enqueue_in(runs: &Path, capture: &str, finish: bool, seq: u64) -> anyhow::Result<Option<Entry>> {
    if capture.is_empty() || capture.starts_with('.') || capture.contains('/') {
        anyhow::bail!("not a capture name: {capture:?}");
    }
    if read(runs, capture).is_some_and(|e| e.state.active()) {
        return Ok(None);
    }
    let now = util::now();
    let e = Entry {
        capture: capture.to_string(),
        state: State::Queued,
        waiting: false,
        seq,
        queued: now.clone(),
        since: now.clone(),
        started: None,
        finished: None,
        finish,
        resumed: 0,
        error: None,
        history: vec![Step { state: State::Queued, at: now, waiting: false }],
    };
    write(runs, &e)?;
    Ok(Some(e))
}

// ---------------------------------------------------------------- watch's processor

/// The real processor: capture::finish (if asked), then pipeline::process under the slots.
pub fn processor() -> Processor {
    Arc::new(|e: &Entry, ctx: &Ctx| {
        let cfg = crate::config::get();
        let img = cfg.paths.images.join(&e.capture);
        // capture::finish does nothing for a DVD and only checks a Blu-ray whose titles are written (the decrypt
        // ran during capture); only a decrypt still to do takes a rip slot.
        let summary = std::fs::read_to_string(img.join("summary.json")).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
        let bluray = summary.is_some_and(|v| v["kind"] == "bluray");
        if e.finish && bluray {
            if img.join("titles/index.json").exists() {
                ctx.stage(State::Finishing);
                crate::capture::finish(&img, None)?;
            } else {
                ctx.rip(State::Finishing, || crate::capture::finish(&img, None))?;
            }
        }
        let r = crate::pipeline::process_in(&e.capture, true, ctx)?;
        let held = r.get("hold").and_then(serde_json::Value::as_array).is_some_and(|h| !h.is_empty());
        Ok(if held { Outcome::Held } else { Outcome::Done })
    })
}

// ---------------------------------------------------------------- CLI

fn ago(t: &str, now: chrono::DateTime<chrono::Utc>) -> String {
    let Ok(t) = chrono::DateTime::parse_from_rfc3339(t) else { return "?".into() };
    let s = (now - t.with_timezone(&chrono::Utc)).num_seconds().max(0);
    if s < 120 {
        format!("{s}s")
    } else if s < 7200 {
        format!("{}m", s / 60)
    } else if s < 172800 {
        format!("{}h{:02}m", s / 3600, s % 3600 / 60)
    } else {
        format!("{}d", s / 86400)
    }
}

/// One line per entry: capture, state (and whether it waits for a slot), how long in it, since queued.
pub fn render(entries: &[Entry], now: chrono::DateTime<chrono::Utc>) -> String {
    let mut out = String::new();
    let w = entries.iter().map(|e| e.capture.len()).max().unwrap_or(7).max(7);
    out.push_str(&format!("{:<w$}  {:<26}  {:>8}  {:>8}  {}\n", "CAPTURE", "STATE", "FOR", "QUEUED", "NOTE"));
    for e in entries {
        let st = if e.waiting { format!("{} (waiting for a slot)", e.state.as_str()) } else { e.state.as_str().to_string() };
        let note = match (&e.error, e.resumed) {
            (Some(err), _) => err.lines().next().unwrap_or("").chars().take(100).collect::<String>(),
            (None, 0) => String::new(),
            (None, n) => format!("resumed after {n} restart(s)"),
        };
        out.push_str(&format!("{:<w$}  {:<26}  {:>8}  {:>8}  {}\n", e.capture, st, ago(&e.since, now), ago(&e.queued, now), note));
    }
    out
}

pub fn cli(args: &[String]) -> anyhow::Result<()> {
    let runs = &crate::config::get().paths.runs;
    if args.first().map(String::as_str) == Some("add") {
        let usage = "usage: disc-ripper queue add CAPTURE [--reidentify]";
        let rest = &args[1..];
        if let Some(a) = rest.iter().find(|a| a.starts_with("--") && *a != "--reidentify") {
            anyhow::bail!("unknown option {a}; {usage}");
        }
        let Some(c) = rest.iter().find(|a| !a.starts_with("--")) else { anyhow::bail!("{usage}") };
        if !crate::config::get().paths.images.join(c).exists() {
            anyhow::bail!("no capture {c} under {}", crate::config::get().paths.images.display());
        }
        if read(runs, c).is_some_and(|e| e.state.active()) {
            println!("{c} is already queued or in progress");
            return Ok(());
        }
        if rest.iter().any(|a| a == "--reidentify") {
            crate::pipeline::reidentify(c)?;
        }
        let seq = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0) as u64;
        match enqueue_in(runs, c, true, seq)? {
            Some(_) => println!("queued {c}"),
            None => println!("{c} is already queued or in progress"),
        }
        return Ok(());
    }
    let all = args.iter().any(|a| a == "--all");
    if let Some(a) = args.iter().find(|a| *a != "--all" && *a != "--json") {
        anyhow::bail!("usage: disc-ripper queue [--all] [--json] | queue add CAPTURE [--reidentify]  (unknown argument {a})");
    }
    let entries: Vec<Entry> = list(runs).into_iter().filter(|e| all || e.state.active()).collect();
    if args.iter().any(|a| a == "--json") {
        println!("{}", serde_json::to_string_pretty(&entries)?);
    } else if entries.is_empty() {
        println!("{}", if all { "the queue is empty" } else { "nothing waiting (--all lists finished captures too)" });
    } else {
        print!("{}", render(&entries, chrono::Utc::now()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    fn no_fail() -> OnFail {
        Arc::new(|_, _| {})
    }

    fn wait_until(what: &str, secs: u64, f: impl Fn() -> bool) {
        let t = Instant::now();
        while !f() {
            assert!(t.elapsed() < Duration::from_secs(secs), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn states(runs: &Path) -> Vec<(String, State)> {
        list(runs).into_iter().map(|e| (e.capture, e.state)).collect()
    }

    /// A restart while one capture is mid-rip and one waits: the new queue resumes both, in order, once each.
    #[test]
    fn resumes_after_a_restart() {
        let d = tempfile::tempdir().unwrap();
        let runs = d.path();
        // First life: the stage never returns (the container is stopped while it runs).
        let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
        let hold_rx = Arc::new(Mutex::new(hold_rx));
        let stuck: Processor = Arc::new(move |_e, ctx| {
            ctx.rip(State::Ripping, || hold_rx.lock().unwrap().recv().ok());
            Ok(Outcome::Done)
        });
        let q1 = Queue::new(runs, 1, 1, stuck, no_fail());
        q1.start();
        for c in ["A", "B", "C", "D"] {
            q1.enqueue(c, true).unwrap();
        }
        // Three workers took A, B and C; A (the oldest) has the one rip slot, B and C wait for it.
        let ripping = |c: &str, waiting: bool| read(runs, c).is_some_and(|e| e.state == State::Ripping && e.waiting == waiting);
        wait_until("A ripping", 5, || ripping("A", false));
        wait_until("B waiting for the rip slot", 5, || ripping("B", true));
        wait_until("C waiting for the rip slot", 5, || ripping("C", true));
        assert_eq!(read(runs, "D").unwrap().state, State::Queued);
        std::mem::forget(hold_tx); // the old workers stay stuck, as if killed

        // Second life on the same folder.
        let order = Arc::new(Mutex::new(Vec::new()));
        let o = Arc::clone(&order);
        let ok: Processor = Arc::new(move |e, ctx| {
            ctx.agent(State::Identifying, || {
                o.lock().unwrap().push(e.capture.clone());
                // Long enough for the other worker to be in line for the slot.
                std::thread::sleep(Duration::from_millis(30));
            });
            Ok(Outcome::Done)
        });
        let q2 = Queue::new(runs, 1, 1, ok, no_fail());
        let resumed = q2.resume();
        let st = |c: &str, s: State| (c.to_string(), s);
        assert_eq!(resumed, vec![st("A", State::Ripping), st("B", State::Ripping), st("C", State::Ripping), st("D", State::Queued)]);
        q2.start();
        wait_until("all done", 5, || states(runs).iter().all(|(_, s)| *s == State::Done));
        assert_eq!(*order.lock().unwrap(), vec!["A", "B", "C", "D"]);
        assert_eq!(read(runs, "A").unwrap().resumed, 1);
        assert_eq!(read(runs, "D").unwrap().resumed, 0);
        let h: Vec<(State, bool)> = read(runs, "D").unwrap().history.iter().map(|s| (s.state, s.waiting)).collect();
        assert_eq!(h, vec![(State::Queued, false), (State::Identifying, true), (State::Identifying, false), (State::Done, false)]);
        let h: Vec<State> = read(runs, "A").unwrap().history.iter().map(|s| s.state).collect();
        assert_eq!(&h[h.len() - 4..], &[State::Queued, State::Identifying, State::Identifying, State::Done]);
    }

    /// Concurrency 1: one agent session and one rip at a time, in queue order, but identify and rip overlap.
    #[test]
    fn concurrency_one_runs_one_at_a_time() {
        let d = tempfile::tempdir().unwrap();
        let runs = d.path();
        let (agent_now, agent_max, rip_now, rip_max, both) =
            (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let order = Arc::new(Mutex::new(Vec::new()));
        let (an, am, rn, rm, b, o) = (agent_now.clone(), agent_max.clone(), rip_now.clone(), rip_max.clone(), both.clone(), order.clone());
        let p: Processor = Arc::new(move |e, ctx| {
            ctx.agent(State::Identifying, || {
                o.lock().unwrap().push(e.capture.clone());
                am.fetch_max(an.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                // Look halfway through: is the previous disc ripping meanwhile?
                std::thread::sleep(Duration::from_millis(30));
                if rn.load(Ordering::SeqCst) > 0 {
                    b.fetch_add(1, Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_millis(30));
                an.fetch_sub(1, Ordering::SeqCst);
            });
            ctx.rip(State::Ripping, || {
                rm.fetch_max(rn.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(60));
                rn.fetch_sub(1, Ordering::SeqCst);
            });
            Ok(Outcome::Done)
        });
        let q = Queue::new(runs, 1, 1, p, no_fail());
        for c in ["d1", "d2", "d3", "d4", "d5"] {
            q.enqueue(c, false).unwrap();
        }
        q.start();
        wait_until("all done", 10, || states(runs).iter().all(|(_, s)| *s == State::Done));
        assert_eq!(agent_max.load(Ordering::SeqCst), 1);
        assert_eq!(rip_max.load(Ordering::SeqCst), 1);
        assert_eq!(*order.lock().unwrap(), vec!["d1", "d2", "d3", "d4", "d5"]);
        assert!(both.load(Ordering::SeqCst) > 0, "identify never overlapped a rip");
    }

    /// Queuing never waits for the stages, however slow they are; a capture already queued is not queued twice.
    #[test]
    fn enqueue_never_waits() {
        let d = tempfile::tempdir().unwrap();
        let runs = d.path();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let rx = Arc::new(Mutex::new(rx));
        let slow: Processor = Arc::new(move |_e, ctx| {
            ctx.agent(State::Identifying, || rx.lock().unwrap().recv().ok());
            Ok(Outcome::Done)
        });
        let q = Queue::new(runs, 1, 1, slow, no_fail());
        q.start();
        let t = Instant::now();
        for i in 0..20 {
            q.enqueue(&format!("disc{i:02}"), true).unwrap();
        }
        q.enqueue("disc00", true).unwrap();
        assert!(t.elapsed() < Duration::from_secs(2), "queuing took {:?}", t.elapsed());
        assert_eq!(list(runs).len(), 20);
        wait_until("disc00 identifying", 5, || read(runs, "disc00").is_some_and(|e| e.state == State::Identifying && !e.waiting));
        drop(tx);
    }

    #[test]
    fn failures_are_recorded_and_reported() {
        let d = tempfile::tempdir().unwrap();
        let runs = d.path();
        let failed = Arc::new(Mutex::new(Vec::new()));
        let f = failed.clone();
        let p: Processor = Arc::new(|e, _ctx| match e.capture.as_str() {
            "bad" => anyhow::bail!("makemkv exited 1"),
            "boom" => panic!("boom"),
            _ => Ok(Outcome::Held),
        });
        let q = Queue::new(runs, 1, 1, p, Arc::new(move |c, why| f.lock().unwrap().push(format!("{c}: {why}"))));
        for c in ["bad", "boom", "fine"] {
            q.enqueue(c, false).unwrap();
        }
        q.start();
        wait_until("all finished", 5, || states(runs).iter().all(|(_, s)| !s.active()));
        assert_eq!(states(runs), vec![("bad".into(), State::Failed), ("boom".into(), State::Failed), ("fine".into(), State::Held)]);
        assert_eq!(read(runs, "bad").unwrap().error.as_deref(), Some("makemkv exited 1"));
        // The entry is written before the failure is reported.
        wait_until("both failures reported", 5, || failed.lock().unwrap().len() == 2);
        let mut fl = failed.lock().unwrap().clone();
        fl.sort();
        assert_eq!(fl, vec!["bad: makemkv exited 1", "boom: it panicked (see the log)"]);
        // A failed capture can be queued again: it runs (and here fails) a second time.
        q.enqueue("bad", false).unwrap();
        wait_until("bad run again", 5, || failed.lock().unwrap().len() == 3);
        assert_eq!(read(runs, "bad").unwrap().history.iter().filter(|s| s.state == State::Queued).count(), 1);
    }

    #[test]
    fn too_many_restarts_fail() {
        let d = tempfile::tempdir().unwrap();
        let runs = d.path();
        let mut e = enqueue_in(runs, "X", true, 1).unwrap().unwrap();
        e.state = State::Identifying;
        e.resumed = MAX_RESUMES - 1;
        write(runs, &e).unwrap();
        let p: Processor = Arc::new(|_, _| Ok(Outcome::Done));
        let q = Queue::new(runs, 1, 1, p, no_fail());
        assert!(q.resume().is_empty());
        let e = read(runs, "X").unwrap();
        assert_eq!(e.state, State::Failed);
        assert!(e.error.unwrap().contains("interrupted 3 times"));
    }

    #[test]
    fn render_shows_state_and_times() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z").unwrap().with_timezone(&chrono::Utc);
        let d = tempfile::tempdir().unwrap();
        let mut e = enqueue_in(d.path(), "MAD_MEN_S2_D3-20261219-1000", true, 1).unwrap().unwrap();
        e.queued = "2026-12-19T10:00:00+00:00".into();
        e.state = State::Identifying;
        e.waiting = true;
        e.since = "2026-12-19T11:55:00+00:00".into();
        let r = render(&[e], now);
        assert!(r.contains("identifying (waiting for a slot)"), "{r}");
        assert!(r.contains("300s") || r.contains("5m"), "{r}");
        assert!(r.contains("2h00m"), "{r}");
    }
}
