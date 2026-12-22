//! One disc end to end, and the drive watcher. (owner: ops worker)
//!
//!   disc-ripper process CAPTURE [--no-apply] [--reidentify]   identify, rip, plan, review if held, file
//!   disc-ripper watch [DEVICE ...]             capture each inserted disc, eject, queue it for processing
//!
//! Run folder: <runs>/<capture>/ holds every agent run (identifier, reviewer), rip.json, filing.json, result.json.
//! A plan held only for confidence goes to the reviewer agent; it is filed only if the reviewer approves and every
//! planned episode is confirmed on screen (by the identifier or the reviewer), lies between two confirmed ones, or was
//! matched to TMDb's synopsis by the reviewer in an unbroken run next to a confirmed one.
//! Otherwise the rips stay in staging and the webhook says why, except for a disc held only because it is already
//! in the library (`already_exists`): its rips are deleted from staging (the image is kept, so it can be ripped
//! again with `disc-ripper queue add`). A rip staging has no room for is not started: the disc is held as
//! `staging_space` with the space it needs and the space free.

use crate::tmdb::{g, s, show};
use crate::util::{self, Refused};
use crate::queue::{self, Queue, State};
use crate::{capture, config, drive, file, identify, notify, ops, rip};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;


/// A notification with a one-line summary (see notify.rs for the targets).
pub fn notify_simple(kind: notify::Kind, text: String, capture: Option<&str>, device: Option<&str>) {
    let mut ev = notify::Event::new(kind, text);
    ev.capture = capture.map(String::from);
    ev.device = device.map(String::from);
    notify::send(&ev);
}

fn read_json(p: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
}

/// The episode numbers a plan files.
pub fn planned_episodes(p: &Value) -> Vec<i64> {
    let re = Regex::new(r" - s\d+e(\d+)").unwrap();
    let mut out = Vec::new();
    for mv in p["moves"].as_array().into_iter().flatten() {
        let ds: Vec<String> = if mv.get("dsts").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) || s(mv, "what") == "episode" {
            file::destinations(mv)
        } else {
            vec![]
        };
        for d in ds {
            if let Some(m) = re.captures(&d) {
                out.push(m[1].parse().unwrap_or(0));
            }
        }
    }
    out
}

/// None when each planned episode is confirmed (identifier's map or the reviewer) or lies between two that are, or
/// is one the reviewer settled by its story matching TMDb's synopsis (`by_synopsis`) and sits in an unbroken run of
/// covered episodes reaching a confirmed one: a disc of consecutive episodes with one card and the rest matched by
/// synopsis passes, a synopsis match cut off from every confirmed episode does not. At least one episode must be
/// confirmed on screen.
pub fn coverage_problem(p: &Value, run_dir: &Path, seen: &[i64], by_synopsis: &[i64]) -> Option<String> {
    let eps = read_json(&run_dir.join("episodes.json")).unwrap_or_else(|| json!({}));
    let mut confirmed: BTreeSet<i64> = seen.iter().copied().collect();
    for t in eps["titles"].as_array().into_iter().flatten() {
        confirmed.extend(t["confirmed"].as_array().into_iter().flatten().filter_map(Value::as_i64));
    }
    let confirmed: Vec<i64> = confirmed.into_iter().collect();
    let (Some(&lo), Some(&hi)) = (confirmed.first(), confirmed.last()) else {
        return Some("no episode was confirmed on screen".into());
    };
    let matched: BTreeSet<i64> = by_synopsis.iter().copied().collect();
    let (mut from, mut to) = (lo, hi);
    while matched.contains(&(from - 1)) {
        from -= 1;
    }
    while matched.contains(&(to + 1)) {
        to += 1;
    }
    let loose: Vec<i64> =
        planned_episodes(p).into_iter().filter(|n| !(confirmed.contains(n) || (lo < *n && *n < hi) || (from <= *n && *n <= to))).collect();
    if loose.is_empty() {
        None
    } else if matched.is_empty() {
        Some(format!("episodes {loose:?} are neither confirmed nor between confirmed ones ({confirmed:?})"))
    } else {
        Some(format!(
            "episodes {loose:?} are neither confirmed, between confirmed ones ({confirmed:?}), nor matched by synopsis next to them ({:?})",
            matched.into_iter().collect::<Vec<_>>()
        ))
    }
}

/// The episode numbers the reviewer settled by synopsis: `synopsis_episodes` entries that name an episode and say
/// what was seen or heard (an entry without its evidence does not count).
pub fn synopsis_episodes(rv: &Value) -> Vec<i64> {
    rv["synopsis_episodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| !s(e, "seen").trim().is_empty() && !s(e, "synopsis").trim().is_empty())
        .filter_map(|e| e["episode"].as_i64())
        .collect()
}

fn staged_name(capture: &str, f: &str) -> String {
    format!("staging/{capture}/{}", Path::new(f).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
}

/// The prompt the reviewer gets for a held plan. The plan it is shown is a copy with staged names, so the plan
/// that is filed keeps its real source paths.
pub fn review_prompt(capture: &str, p: &Value, rip: &Value) -> String {
    let staged: Vec<Value> = rip["files"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| json!({"file": staged_name(capture, s(f, "file")), "title": g(f, "title"), "length_s": g(f, "length_s"), "chapters": g(f, "chapters")}))
        .collect();
    let mut shown = p.clone();
    shown.as_object_mut().unwrap().remove("identity");
    for mv in shown["moves"].as_array_mut().into_iter().flatten() {
        mv["src"] = json!(staged_name(capture, s(mv, "src")));
    }
    let holds = file::hold_messages(p);
    format!(
        "Disc image `{capture}`. The identifier's answer: {}.\nRipped files: {}\nThe plan (held because: {}):\n{}\nCheck it and call `approve`.",
        p["identity"],
        Value::Array(staged),
        holds.join("; "),
        serde_json::to_string_pretty(&shown).unwrap_or_default()
    )
}

/// Run the reviewer on a held plan; its answer (review.reviewer.json), or a refusal if it gave none. An earlier
/// reviewer's files (a review of an earlier plan) go to `stale-review-<time>/` first: the verdict is this run's
/// and `approve` takes one per run.
pub fn review(capture: &str, run_dir: &Path, p: &Value, rip: &Value) -> anyhow::Result<Value> {
    if let Some(d) = identify::move_aside(run_dir, "stale-review", identify::REVIEWER_FILES, "the plan is reviewed again")? {
        eprintln!("{capture}: the earlier review is set aside in {}", d.display());
    }
    identify::run_agent("reviewer", run_dir, capture, &review_prompt(capture, p, rip), true)?;
    Ok(read_json(&run_dir.join("review.reviewer.json")).unwrap_or_else(|| json!({"approve": false, "problems": ["the reviewer did not answer"]})))
}

fn write_json(p: &Path, v: &Value) -> anyhow::Result<()> {
    std::fs::write(p, serde_json::to_string_pretty(v)?)?;
    Ok(())
}

/// One disc image from identification to the library: identify (unless done), rip (unless staged), plan, review a
/// plan held only for confidence, file (if `apply`), notify. Refuses a capture whose summary.json says it is not
/// verified (a Blu-ray decrypt that failed or could not write its titles: `disc-ripper finish` it first; a DVD
/// image holding other sectors' data: insert the disc again).
pub fn process(capture: &str, apply: bool) -> anyhow::Result<Value> {
    let slots = queue::Slots::new(1, 1);
    process_in(capture, apply, &queue::Ctx { slots: &slots, seq: 0, report: &|_, _| {} })
}

/// `process` as one queue job: identify and review hold an agent slot, the rip a rip slot, and each stage is
/// reported to the queue (src/queue.rs).
pub fn process_in(capture: &str, apply: bool, ctx: &queue::Ctx) -> anyhow::Result<Value> {
    let cfg = config::get();
    let summary = read_json(&cfg.paths.images.join(capture).join("summary.json")).unwrap_or_else(|| json!({}));
    if summary.get("verified") == Some(&json!(false)) {
        let how = if summary["kind"] == "bluray" { "; run `disc-ripper finish` on it first" } else { "" };
        anyhow::bail!("capture {capture} is not verified ({}){how}", s(&summary, "unverified"));
    }
    let run_dir = cfg.paths.runs.join(capture);
    std::fs::create_dir_all(&run_dir)?;
    let mut result = json!({"capture": capture, "started": util::now()});
    // An identification made without seeing the disc (the image was missing), before the image was last
    // written, or by an older identifier is set aside and the identifier runs again.
    if let Some(why) = identify::stale(&run_dir, identify::image_file(capture).as_deref()) {
        let old = identify::set_aside(&run_dir, &why)?;
        eprintln!("{capture}: identifying again: the earlier identification is not used: {why}");
        result["reidentified"] = json!({"why": why, "old": old.map(|p| p.display().to_string())});
    }
    if !run_dir.join("identify.json").exists() {
        ctx.agent(State::Identifying, || identify::identify(capture, None, false, true, Some(&run_dir)))?;
    }
    let ident = read_json(&run_dir.join("identify.json")).unwrap_or_else(|| json!({}));
    result["identity"] = json!({"kind": g(&ident, "kind"), "title": g(&ident, "title"), "year": g(&ident, "year"), "season": g(&ident, "season"), "confidence": g(&ident, "confidence")});
    let staged = cfg.paths.staging.join(capture).join("rip.json");
    // A complete earlier rip is used again; anything else (no rip.json, files gone, nothing ripped) is ripped
    // anew, and the rip clears what the earlier one left in staging.
    let rip_res = match read_json(&staged).filter(rip::complete) {
        Some(r) => r,
        None => match ctx.rip(State::Ripping, || rip::rip(capture, None)) {
            Ok(r) => r,
            Err(e) if e.downcast_ref::<rip::NoSpace>().is_some() => {
                let ns = e.downcast_ref::<rip::NoSpace>().unwrap();
                return Ok(hold_for_space(capture, &run_dir, result, &ident, ns));
            }
            Err(e) => return Err(e),
        },
    };
    ctx.stage(State::Filing);
    write_json(&run_dir.join("rip.json"), &rip_res)?;
    let mut p = file::plan(&run_dir, &rip_res)?;
    // The reviewer agent may clear a plan held only for low confidence; every other kind needs a person.
    let kinds = file::hold_kinds(&p);
    if config::get().filing.review && !kinds.is_empty() && kinds.iter().all(|k| k == "low_confidence") {
        let rv = ctx.agent(State::Reviewing, || review(capture, &run_dir, &p, &rip_res))?;
        ctx.stage(State::Filing);
        let mut holds = Vec::new();
        if rv.get("approve").and_then(Value::as_bool) == Some(true) {
            let seen: Vec<i64> = rv["confirmed_episodes"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect();
            let by_synopsis = synopsis_episodes(&rv);
            if let Some(problem) = coverage_problem(&p, &run_dir, &seen, &by_synopsis) {
                holds.push(file::hold(
                    "unconfirmed_episodes",
                    problem,
                    None,
                    json!({"confirmed_by_reviewer": seen, "matched_by_synopsis": by_synopsis}),
                ));
            }
        } else {
            let probs: Vec<String> = rv["problems"].as_array().into_iter().flatten().map(show).collect();
            holds.push(file::hold(
                "reviewer_rejected",
                format!("the reviewer did not approve: {}", probs.join("; ")),
                None,
                json!({"problems": rv["problems"], "fixes": rv["fixes"]}),
            ));
        }
        // The reviewer can also find that the disc contradicts the database: that goes to a person.
        holds.extend(file::disagreement_holds(&rv, "reviewer"));
        p["review"] = rv;
        p["hold"] = json!(holds);
    }
    let held = p["hold"].as_array().is_some_and(|h| !h.is_empty());
    if !held && apply {
        p["done"] = file::apply(&p)?;
    }
    if drop_staging(&file::hold_kinds(&p)) && ops::image(capture).is_ok() {
        let dir = cfg.paths.staging.join(capture);
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => p["staging_dropped"] = json!(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => eprintln!("could not delete {}: {e}", dir.display()),
        }
    }
    write_json(&run_dir.join("filing.json"), &p)?;
    let filed = p.get("done").and_then(Value::as_array).is_some_and(|d| !d.is_empty());
    result["finished"] = json!(util::now());
    result["filed"] = json!(filed);
    result["hold"] = g(&p, "hold");
    result["folder"] = g(&p, "folder");
    if p.get("staging_dropped").is_some() {
        result["staging_dropped"] = json!(true);
    }
    // A disc TMDb does not list, named by the agent (filed, or held not_on_tmdb).
    let unlisted = p.get("unlisted").and_then(Value::as_bool) == Some(true);
    if unlisted {
        result["tmdb"] = Value::Null;
        result["unlisted"] = json!(true);
    }
    write_json(&run_dir.join("result.json"), &result)?;
    let name = display_name(&ident);
    let mut ev = if filed {
        let how = if unlisted { " (not on TMDb)" } else { "" };
        notify::Event::new(notify::Kind::Filed, format!("Filed {name}{how} into {}.", show(&g(&p, "folder"))))
    } else {
        let dropped = if p.get("staging_dropped").is_some() { " Its rips were deleted from staging; the image is kept." } else { "" };
        let mut ev = notify::Event::new(notify::Kind::Held, format!("Held {capture} ({name}):{dropped}"));
        ev.holds = p["hold"].as_array().cloned().unwrap_or_default();
        ev
    };
    ev.capture = Some(capture.to_string());
    ev.identity = result["identity"].clone();
    ev.folder = p.get("folder").and_then(Value::as_str).map(String::from);
    ev.run_dir = Some(run_dir.display().to_string());
    ev.filed_paths = crate::hooks::filed_paths(&p["done"]);
    // The notification first: command hooks on `filed` are queued by it, and retention keeps the image while they
    // are pending (they may copy it somewhere); once they succeed, the hook thread runs after_filing again.
    notify::send(&ev);
    if filed {
        crate::retention::after_filing(capture);
    }
    Ok(result)
}

/// A plan held only because the disc is already in the library: its rips need not stay in staging (the image
/// does, so it can be ripped again).
pub fn drop_staging(kinds: &[String]) -> bool {
    !kinds.is_empty() && kinds.iter().all(|k| k == "already_exists")
}

fn display_name(ident: &Value) -> String {
    let mut name = format!("{} ({})", show(&g(ident, "title")), show(&g(ident, "year")));
    if ident.get("season").is_some_and(|v| !v.is_null() && v.as_i64() != Some(0)) {
        name.push_str(&format!(" season {}", show(&ident["season"])));
    }
    name
}

/// The rip did not start for lack of staging space: hold the disc as `staging_space` (result.json, a notification).
fn hold_for_space(capture: &str, run_dir: &Path, mut result: Value, ident: &Value, ns: &rip::NoSpace) -> Value {
    let h = file::hold(
        "staging_space",
        format!("not ripped: {ns}; free space, then `disc-ripper queue add {capture}`"),
        None,
        json!({"need_bytes": ns.need, "free_bytes": ns.free, "dir": ns.dir.display().to_string()}),
    );
    result["finished"] = json!(util::now());
    result["filed"] = json!(false);
    result["hold"] = json!([h.clone()]);
    if let Err(e) = write_json(&run_dir.join("result.json"), &result) {
        eprintln!("{capture}: could not write result.json: {e:#}");
    }
    let mut ev = notify::Event::new(notify::Kind::Held, format!("Held {capture} ({}):", display_name(ident)));
    ev.holds = vec![h];
    ev.capture = Some(capture.to_string());
    ev.identity = result["identity"].clone();
    ev.run_dir = Some(run_dir.display().to_string());
    notify::send(&ev);
    result
}

// ---------------------------------------------------------------- drive watcher

/// The queue `watch` feeds: [agent] concurrency and [rip] concurrency, failures notified.
fn start_queue() -> std::sync::Arc<Queue> {
    let cfg = config::get();
    let on_fail: queue::OnFail = std::sync::Arc::new(|capture: &str, why: &str| {
        notify_simple(notify::Kind::Failed, format!("Processing {capture} failed: {why}"), Some(capture), None)
    });
    let q = Queue::new(&cfg.paths.runs, cfg.agent.concurrency, cfg.rip.concurrency, queue::processor(), on_fail);
    let resumed = q.resume();
    if !resumed.is_empty() {
        let names: Vec<String> = resumed.iter().map(|(c, st)| format!("{c} ({})", st.as_str())).collect();
        notify_simple(notify::Kind::Resumed, format!("Resumed {} disc(s) after a restart: {}.", resumed.len(), names.join(", ")), None, None);
    }
    q.start();
    q
}

/// Waits before each new try of a capture that stopped before it made its image folder (capture::NotStarted:
/// a status race, an unreadable size, too little space, which the hourly retention sweep may free). After the
/// last one the disc is ejected (capture.eject) so whoever is at the drive sees it was not taken.
pub const CAPTURE_RETRY_WAITS: [Duration; 3] = [Duration::from_secs(60), Duration::from_secs(5 * 60), Duration::from_secs(30 * 60)];

/// What the watcher does after a failed capture.
#[derive(Debug, PartialEq, Eq)]
pub enum AfterFailure {
    /// Try the same disc again after this long.
    Retry(Duration),
    /// No more tries: eject (if capture.eject) and wait for another disc.
    GiveUp { eject: bool },
}

/// `failures`: how many captures of this disc have failed, this one included. `started`: the capture made its
/// image folder before it failed (read for hours, or a Blu-ray decrypt that ran out of space or did not verify):
/// not retried, and the disc stays in the drive as before; reinserting it (in either drive) continues that
/// capture where it stopped (capture.resume).
pub fn after_capture_failure(failures: usize, started: bool) -> AfterFailure {
    if started {
        return AfterFailure::GiveUp { eject: false };
    }
    match CAPTURE_RETRY_WAITS.get(failures.saturating_sub(1)) {
        Some(d) => AfterFailure::Retry(*d),
        None => AfterFailure::GiveUp { eject: config::get().capture.eject },
    }
}

fn minutes(d: Duration) -> String {
    let m = d.as_secs().div_ceil(60);
    if m == 1 { "1 minute".into() } else { format!("{m} minutes") }
}

/// Capture every disc inserted into one drive, eject it, and queue the image (src/queue.rs), so the drive is
/// free for the next disc while earlier ones are identified, ripped and filed. A capture that fails before it
/// made its image folder is tried again (CAPTURE_RETRY_WAITS), then the disc is ejected; every failure is a
/// capture_failed notification, which notify::send also writes to stderr and <runs>/notify.log.
pub fn watch_drive(dev: &str, poll: Duration, q: &Queue) -> ! {
    // The disc last tried: (label, uuid, bytes), its failed captures, and when to try it again (None: not again).
    let mut seen: Option<(String, Option<String>, Option<u64>)> = None;
    let mut failures = 0usize;
    let mut retry_at: Option<std::time::Instant> = None;
    loop {
        if drive::status(dev) != "disc_ok" {
            seen = None;
            failures = 0;
            retry_at = None;
            std::thread::sleep(poll);
            continue;
        }
        let info = drive::disc_info(dev);
        let key = (info.label.clone(), info.uuid.clone(), info.bytes);
        if info.kind == drive::Kind::None {
            std::thread::sleep(poll);
            continue;
        }
        if seen.as_ref() == Some(&key) {
            // Same disc: wait for its retry, or for it to leave the drive once given up on.
            if retry_at.is_none_or(|t| std::time::Instant::now() < t) {
                std::thread::sleep(poll);
                continue;
            }
        } else {
            failures = 0;
        }
        seen = Some(key);
        retry_at = None;
        let kind = serde_json::to_value(info.kind).ok().map(|v| show(&v)).unwrap_or_default();
        let label = if info.label.is_empty() { "a disc" } else { &info.label };
        let attempt = if failures > 0 { format!(" (try {})", failures + 1) } else { String::new() };
        let cfg = config::get();
        let resuming = if cfg.capture.resume { capture::resume_candidates(&cfg.paths.images, &info).into_iter().next() } else { None };
        let text = match resuming.as_ref().and_then(|d| d.file_name()) {
            Some(n) => format!("Continuing the capture {} of {label} ({kind}) from {dev}{attempt}.", n.to_string_lossy()),
            None => format!("Capturing {label} ({kind}) from {dev}{attempt}."),
        };
        notify_simple(notify::Kind::Capturing, text, None, Some(dev));
        let out: PathBuf = match capture::capture(dev, None) {
            Ok(o) => o,
            Err(e) => {
                failures += 1;
                let started = e.downcast_ref::<capture::NotStarted>().is_none();
                let what = if e.downcast_ref::<Refused>().is_some() || !started {
                    format!("{label} not captured from {dev}: {e}")
                } else {
                    format!("Capture of {label} failed on {dev}: {e:#}")
                };
                let next = match after_capture_failure(failures, started) {
                    AfterFailure::Retry(d) => {
                        retry_at = Some(std::time::Instant::now() + d);
                        format!("Trying again in {}.", minutes(d))
                    }
                    AfterFailure::GiveUp { eject } => {
                        if eject {
                            drive::eject(dev);
                        }
                        match (started, eject) {
                            (true, _) => "Not retried; the disc stays in the drive: eject and reinsert it (in either drive) to capture it again; a capture that left sectors unread continues where it stopped.".to_string(),
                            (false, true) => format!("Gave up after {failures} tries and ejected the disc."),
                            (false, false) => format!("Gave up after {failures} tries: eject and reinsert the disc to try again."),
                        }
                    }
                };
                notify_simple(notify::Kind::CaptureFailed, format!("{what}. {next}"), None, Some(dev));
                continue;
            }
        };
        failures = 0;
        if config::get().capture.eject {
            drive::eject(dev);
        }
        let name = out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        // Writes one file; the queue's workers do the rest.
        if let Err(e) = q.enqueue(&name, true) {
            notify_simple(notify::Kind::Failed, format!("Could not queue {name}: {e:#}"), Some(&name), Some(dev));
        }
    }
}

/// Watch several drives at once.
pub fn watch(devices: &[String]) {
    // Say at start when OCR cannot work, rather than leaving the identifier to find out mid-disc.
    match crate::media::ocr::check() {
        Ok(()) => {
            let p = &config::get().paths;
            eprintln!("OCR: {} with models in {}", p.onnxruntime.display(), p.ocr_models.display());
        }
        Err(e) => eprintln!("WARNING: {e}"),
    }
    // Keep the local TheDiscDB copy fresh (thediscdb.update_hours; 0: never).
    let db = &config::get().thediscdb;
    if db.enabled && db.update_hours > 0 {
        let every = Duration::from_secs(db.update_hours * 3600);
        std::thread::spawn(move || loop {
            if let Err(e) = crate::discdb::update() {
                eprintln!("TheDiscDB update failed: {e:#}");
            }
            std::thread::sleep(every);
        });
    }
    // Delete images whose time has come ([retention]; never: nothing to do).
    if config::get().retention.mode != config::Mode::Never {
        std::thread::spawn(|| loop {
            crate::retention::sweep_configured();
            std::thread::sleep(Duration::from_secs(3600));
        });
    }
    // Command hooks a restart interrupted run again.
    let n = crate::hooks::resume(&config::get().paths.runs);
    if n > 0 {
        eprintln!("hooks: queued again {n} event(s) whose hooks had not finished");
    }
    // Resume what a restart left in the queue, then start its workers.
    let q = start_queue();
    let handles: Vec<_> = devices
        .iter()
        .map(|d| {
            let d = d.clone();
            let q = std::sync::Arc::clone(&q);
            std::thread::spawn(move || watch_drive(&d, Duration::from_secs(10), &q))
        })
        .collect();
    for h in handles {
        h.join().ok();
    }
    // No drives: keep working through the queue (e.g. a host that only processes).
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

pub fn cli_process(args: &[String]) -> anyhow::Result<()> {
    let usage = "usage: disc-ripper process CAPTURE [--no-apply] [--reidentify]";
    if let Some(a) = args.iter().find(|a| a.starts_with("--") && *a != "--no-apply" && *a != "--reidentify") {
        anyhow::bail!("unknown option {a}; {usage}");
    }
    let Some(capture) = args.iter().find(|a| !a.starts_with("--")) else {
        anyhow::bail!("{usage}");
    };
    if args.iter().any(|a| a == "--reidentify") {
        reidentify(capture)?;
    }
    let r = process(capture, !args.iter().any(|a| a == "--no-apply"))?;
    println!("{}", serde_json::to_string_pretty(&r)?);
    Ok(())
}

/// `--reidentify`: set the capture's identification aside so the next `process` runs the identifier again.
pub fn reidentify(capture: &str) -> anyhow::Result<()> {
    let run_dir = config::get().paths.runs.join(capture);
    if let Some(d) = identify::set_aside(&run_dir, "asked to identify again (--reidentify)")? {
        eprintln!("{capture}: the earlier identification is set aside in {}", d.display());
    }
    Ok(())
}

pub fn cli_watch(args: &[String]) -> anyhow::Result<()> {
    let devices: Vec<String> = if args.is_empty() { config::get().drives.devices.clone() } else { args.to_vec() };
    watch(&devices);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_shows_a_copy() {
        let p = json!({"kind": "series", "moves": [{"src": "/data/staging/X/B1_t00.mkv", "dst": "tv/S/Season 01/S - s01e01.mkv", "what": "episode"}], "hold": [file::hold("low_confidence", "identity confidence 0.7 below 0.8", None, json!({}))], "identity": {"kind": "series"}});
        let rip = json!({"files": [{"file": "/data/staging/X/B1_t00.mkv", "title": 1, "length_s": 1300}]});
        let prompt = review_prompt("X", &p, &rip);
        assert!(prompt.contains("staging/X/B1_t00.mkv"));
        assert_eq!(p["moves"][0]["src"], "/data/staging/X/B1_t00.mkv");
        assert_eq!(planned_episodes(&p), vec![1]);
    }

    #[test]
    fn drops_staging_only_for_already_exists() {
        let k = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(drop_staging(&k(&["already_exists"])));
        assert!(drop_staging(&k(&["already_exists", "already_exists"])));
        assert!(!drop_staging(&k(&[])));
        assert!(!drop_staging(&k(&["already_exists", "low_confidence"])));
        assert!(!drop_staging(&k(&["rip_failed"])));
    }

    #[test]
    fn capture_retries_are_bounded() {
        // Stopped before the image folder: one retry per wait, then give up (eject per capture.eject).
        for (n, d) in CAPTURE_RETRY_WAITS.iter().enumerate() {
            assert_eq!(after_capture_failure(n + 1, false), AfterFailure::Retry(*d));
        }
        let eject = config::get().capture.eject;
        assert_eq!(after_capture_failure(CAPTURE_RETRY_WAITS.len() + 1, false), AfterFailure::GiveUp { eject });
        // A capture that made its folder is not retried and the disc stays in.
        assert_eq!(after_capture_failure(1, true), AfterFailure::GiveUp { eject: false });
        assert_eq!(minutes(Duration::from_secs(60)), "1 minute");
        assert_eq!(minutes(Duration::from_secs(1800)), "30 minutes");
    }

    fn plan_of(eps: &[i64]) -> Value {
        let moves: Vec<Value> =
            eps.iter().map(|n| json!({"what": "episode", "dst": format!("/lib/Life (2009)/Season 01/Life - s01e{n:02}.mkv")})).collect();
        json!({"moves": moves})
    }

    fn run_with_confirmed(confirmed: &[i64]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let eps = json!({"titles": [{"title": 111, "confirmed": confirmed}]});
        std::fs::write(d.path().join("episodes.json"), eps.to_string()).unwrap();
        d
    }

    #[test]
    fn coverage_accepts_synopsis_run_next_to_a_card() {
        // LIFE_D1: E03 has a card, E01 and E02 none; the reviewer matched both to their synopses.
        let d = run_with_confirmed(&[3]);
        let p = plan_of(&[1, 2, 3]);
        assert!(coverage_problem(&p, d.path(), &[], &[]).unwrap().contains("[1, 2]"));
        assert_eq!(coverage_problem(&p, d.path(), &[], &[1, 2]), None);
        // A match cut off from the confirmed run (E02 unsettled) does not cover E01.
        let msg = coverage_problem(&p, d.path(), &[], &[1]).unwrap();
        assert!(msg.contains("[1, 2]") && msg.contains("synopsis"), "{msg}");
        // Synopsis alone, with nothing confirmed on screen, never files.
        let d0 = run_with_confirmed(&[]);
        assert_eq!(coverage_problem(&p, d0.path(), &[], &[1, 2, 3]).as_deref(), Some("no episode was confirmed on screen"));
        // Bracketing still works; a match after the last confirmed one extends upward.
        let d2 = run_with_confirmed(&[1, 3]);
        assert_eq!(coverage_problem(&plan_of(&[1, 2, 3]), d2.path(), &[], &[]), None);
        assert_eq!(coverage_problem(&plan_of(&[1, 2, 3, 4]), d2.path(), &[], &[4]), None);
    }

    #[test]
    fn synopsis_episodes_need_their_evidence() {
        let rv = json!({"synopsis_episodes": [
            {"episode": 2, "title": 113, "seen": "Komodo dragons hunt a buffalo, 12:30", "synopsis": "reptiles and amphibians"},
            {"episode": 1, "seen": "", "synopsis": "challenges of life"},
            {"episode": 4, "seen": "x"}
        ]});
        assert_eq!(synopsis_episodes(&rv), vec![2]);
        assert!(synopsis_episodes(&json!({"approve": true})).is_empty());
    }
}
