//! Image retention: delete a disc image once its disc is in the library, or move it to an archive folder.
//! (`[retention]`, docs/settings.md)
//!
//!   disc-ripper retention [--apply]    what the setting would delete or archive now (JSON); --apply does it
//!
//! `mode`: never (the default), after_filing (deleted as soon as `process` has filed the disc), after_days
//! (deleted `days` after filing; `watch` sweeps every hour), or archive (moved into `archive_to`, `days` after
//! filing, default 0). An image is deleted or archived only when all of these hold:
//!   - <runs>/<capture>/result.json says it was filed (`filed` true) with no holds;
//!   - the capture is finished (summary.json) with nothing unread (`last.unread_bytes` 0) and no errors
//!     (`last.errors`, the Blu-ray decrypt);
//!   - the folder is a real directory directly under `paths.images`.
//!
//! So held, failed, unfinished and damaged captures are always kept, and so is a capture waiting in the
//! processing queue or being identified or ripped (<runs>/<capture>/queue.json, src/queue.rs), and one whose
//! command hooks are still to run or last failed (<runs>/<capture>/hooks.json, src/hooks.rs). A deletion or
//! move is recorded in <runs>/<capture>/retention.json (when, how many bytes; for a move, where to and each
//! file's sha256).
//!
//! The archive move (`archive`, below) is a copy, then a check, then a delete:
//!   1. copy the folder into <archive_to>/<capture>.partial (files already there with the right size are kept,
//!      so a move interrupted by a restart carries on where it stopped);
//!   2. compare the size and sha256 of every file with the source (a mismatching file is copied once more);
//!   3. rename <capture>.partial to <capture>, rename the source to images/.<capture>.archived (hidden from the
//!      sweep), and delete that.
//!
//! A crash between 3's steps is picked up by the next sweep: both folders present means the archived copy is
//! checked again before the source goes; a leftover images/.<capture>.archived whose archive copy exists is
//! deleted. `archive_to` must exist (a missing folder is an unmounted share, so it is not created) and have room
//! for what is still to copy. One move per capture at a time (a lock file in its run folder).

use crate::config::{self, Mode};
use crate::util;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// What `[retention]` does: the mode, the wait after filing, and for archive where to.
#[derive(Debug, Clone)]
pub struct Policy {
    pub mode: Mode,
    pub days: u64,
    pub archive_to: PathBuf,
}

impl Policy {
    pub fn configured() -> Policy {
        let r = &config::get().retention;
        Policy { mode: r.mode, days: r.days(), archive_to: r.archive_to.clone() }
    }
}

/// Whether the image may be deleted (or archived), and if not why. `now`: for after_days and archive, compared
/// with result.json's `finished`.
pub fn verdict(images: &Path, runs: &Path, capture: &str, mode: Mode, days: u64, now: chrono::DateTime<chrono::Utc>) -> Result<(), String> {
    if mode == Mode::Never {
        return Err("retention mode is never".into());
    }
    if capture.is_empty() || capture.starts_with('.') || capture.contains('/') {
        return Err("not a capture folder name".into());
    }
    let dir = images.join(capture);
    match std::fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err("not a directory (or a symlink)".into()),
        Err(_) => return Err("no image folder".into()),
    }
    let read = |p: &Path| std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
    // Queued again, or mid-stage: identify and rip still read the image. (Filing does not: `process` deletes
    // right after filing, while the queue still says filing.)
    if let Some(q) = crate::queue::read(runs, capture)
        && q.state.active()
        && q.state != crate::queue::State::Filing
    {
        return Err(format!("in the processing queue ({})", q.state.as_str()));
    }
    // Command hooks still to run on this capture, or one that failed (they may need the image: an off-site copy).
    if let Some(why) = crate::hooks::keeps_image(runs, capture) {
        return Err(why);
    }
    let Some(result) = read(&runs.join(capture).join("result.json")) else {
        return Err("not processed (no result.json)".into());
    };
    if result.get("filed").and_then(Value::as_bool) != Some(true) {
        return Err("not filed".into());
    }
    if result.get("hold").and_then(Value::as_array).is_some_and(|h| !h.is_empty()) {
        return Err("held".into());
    }
    let Some(summary) = read(&dir.join("summary.json")) else {
        return Err("capture not finished (no summary.json)".into());
    };
    let last = &summary["last"];
    match last.get("unread_bytes").and_then(Value::as_u64) {
        Some(0) => {}
        Some(n) => return Err(format!("{n} bytes were never read")),
        None => return Err("summary.json does not say how much was read".into()),
    }
    if last.get("errors").and_then(Value::as_array).is_some_and(|e| !e.is_empty()) {
        return Err("the capture recorded errors".into());
    }
    if matches!(mode, Mode::AfterDays | Mode::Archive) {
        let Some(at) = result.get("finished").and_then(Value::as_str).and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()) else {
            return Err("result.json has no filing time".into());
        };
        let due = at.with_timezone(&chrono::Utc) + chrono::Duration::days(days as i64);
        if now < due {
            return Err(format!("kept until {}", due.to_rfc3339_opts(chrono::SecondsFormat::Secs, false)));
        }
    }
    Ok(())
}

fn du(p: &Path) -> u64 {
    let Ok(m) = std::fs::symlink_metadata(p) else { return 0 };
    if !m.is_dir() {
        return m.len();
    }
    std::fs::read_dir(p).into_iter().flatten().flatten().map(|e| du(&e.path())).sum()
}

/// Delete or archive one image if the verdict allows it; what happened (JSON).
pub fn apply_one(images: &Path, runs: &Path, capture: &str, policy: &Policy, apply: bool) -> Value {
    if policy.mode == Mode::Archive {
        return archive_one(images, runs, capture, policy, apply);
    }
    match verdict(images, runs, capture, policy.mode, policy.days, chrono::Utc::now()) {
        Err(why) => json!({"capture": capture, "deleted": false, "kept": why}),
        Ok(()) => {
            let dir = images.join(capture);
            let bytes = du(&dir);
            if !apply {
                return json!({"capture": capture, "deleted": false, "would_delete": true, "bytes": bytes});
            }
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => {
                    let rec = json!({"capture": capture, "deleted": true, "bytes": bytes, "at": util::now(), "mode": policy.mode});
                    record(runs, capture, &rec);
                    rec
                }
                Err(e) => json!({"capture": capture, "deleted": false, "error": e.to_string()}),
            }
        }
    }
}

fn record(runs: &Path, capture: &str, rec: &Value) {
    let run = runs.join(capture);
    if run.is_dir() {
        std::fs::write(run.join("retention.json"), serde_json::to_string_pretty(rec).unwrap_or_default()).ok();
    }
}

/// Where archive moves `capture` (after checking the setting), or why it cannot.
fn archive_dest(images: &Path, capture: &str, archive_to: &Path) -> Result<PathBuf, String> {
    if archive_to.as_os_str().is_empty() {
        return Err("retention.archive_to is not set".into());
    }
    match std::fs::metadata(archive_to) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(format!("archive_to {} is not a folder", archive_to.display())),
        Err(_) => return Err(format!("archive_to {} does not exist (not mounted?)", archive_to.display())),
    }
    let to = archive_to.canonicalize().map_err(|e| format!("archive_to {}: {e}", archive_to.display()))?;
    let img = images.canonicalize().unwrap_or_else(|_| images.to_path_buf());
    if to == img || to.starts_with(img.join(capture)) {
        return Err(format!("archive_to {} is the images folder or inside the image", archive_to.display()));
    }
    Ok(to.join(capture))
}

fn archive_one(images: &Path, runs: &Path, capture: &str, policy: &Policy, apply: bool) -> Value {
    let kept = |why: String| json!({"capture": capture, "archived": false, "kept": why});
    let src = images.join(capture);
    // A move that stopped between deleting steps: finish it (the verdict would say "no image folder").
    let hidden = images.join(format!(".{capture}.archived"));
    if apply && std::fs::symlink_metadata(&hidden).is_ok() && std::fs::symlink_metadata(&src).is_err() {
        cleanup_hidden(images, capture, &policy.archive_to);
    }
    if let Err(why) = verdict(images, runs, capture, policy.mode, policy.days, chrono::Utc::now()) {
        return kept(why);
    }
    let dest = match archive_dest(images, capture, &policy.archive_to) {
        Ok(d) => d,
        Err(why) => return kept(why),
    };
    let bytes = du(&src);
    if !apply {
        let mut r = json!({"capture": capture, "archived": false, "would_archive": true, "bytes": bytes, "to": dest.display().to_string()});
        if let Err(e) = room(&src, &dest, &partial_of(&dest)) {
            r["would_fail"] = json!(e);
        }
        return r;
    }
    let _lock = match Lock::take(&runs.join(capture).join("archive.lock")) {
        Ok(l) => l,
        Err(e) => return kept(e),
    };
    match archive(&src, &dest, &hidden) {
        Ok(files) => {
            let n = files.len();
            let rec = json!({"capture": capture, "archived": true, "to": dest.display().to_string(), "bytes": bytes,
                "files": n, "sha256": files.into_iter().collect::<serde_json::Map<String, Value>>(), "at": util::now(), "mode": policy.mode});
            record(runs, capture, &rec);
            let mut out = rec;
            out.as_object_mut().map(|o| o.remove("sha256"));
            out
        }
        Err(e) => json!({"capture": capture, "archived": false, "error": e, "to": dest.display().to_string()}),
    }
}

fn partial_of(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_owned();
    s.push(".partial");
    PathBuf::from(s)
}

/// Delete images/.<capture>.archived once its archive copy is in place.
fn cleanup_hidden(images: &Path, capture: &str, archive_to: &Path) {
    let hidden = images.join(format!(".{capture}.archived"));
    if !archive_to.as_os_str().is_empty()
        && archive_to.join(capture).is_dir()
        && let Err(e) = std::fs::remove_dir_all(&hidden)
    {
        eprintln!("retention: could not delete {}: {e}", hidden.display());
    }
}

/// Every regular file and symlink under `root`, as paths relative to it, sorted.
fn walk(root: &Path) -> Result<Vec<PathBuf>, String> {
    fn go(root: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
        let rd = std::fs::read_dir(root.join(rel)).map_err(|e| format!("{}: {e}", root.join(rel).display()))?;
        for e in rd {
            let e = e.map_err(|e| e.to_string())?;
            let r = rel.join(e.file_name());
            let t = e.file_type().map_err(|e| e.to_string())?;
            if t.is_dir() {
                go(root, &r, out)?;
            } else {
                out.push(r);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    go(root, Path::new(""), &mut out)?;
    out.sort();
    Ok(out)
}

/// Whether `archive_to` has room for what is not yet in `partial` (files there of the right size count as done).
fn room(src: &Path, dest: &Path, partial: &Path) -> Result<(), String> {
    if dest.exists() {
        return Ok(()); // already copied; only the check and the delete are left
    }
    let mut need = 0u64;
    for rel in walk(src)? {
        let Ok(m) = std::fs::symlink_metadata(src.join(&rel)) else { continue };
        if !m.is_file() {
            continue;
        }
        let have = std::fs::symlink_metadata(partial.join(&rel)).map(|p| p.len()).unwrap_or(0);
        if have != m.len() {
            need += m.len();
        }
    }
    let parent = dest.parent().unwrap_or(dest);
    let free = crate::capture::free_bytes(parent).map_err(|e| format!("{e:#}"))?;
    // 1 GiB to spare beyond the bytes themselves (metadata, other writers).
    let spare = 1u64 << 30;
    if free < need.saturating_add(spare) {
        return Err(format!("{} has {} free, the move needs {} more (plus 1 GiB to spare)", parent.display(), gb(free), gb(need)));
    }
    Ok(())
}

fn gb(b: u64) -> String {
    format!("{:.1} GB", b as f64 / 1e9)
}

fn sha256_file(p: &Path) -> std::io::Result<String> {
    let mut f = std::fs::File::open(p)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Copy `from` to `to` (truncating), returning the sha256 of what was read; the copy is fsynced.
fn copy_hashed(from: &Path, to: &Path) -> std::io::Result<String> {
    let mut r = std::fs::File::open(from)?;
    let mut w = std::fs::File::create(to)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        w.write_all(&buf[..n])?;
    }
    w.sync_all()?;
    if let Ok(m) = r.metadata() {
        w.set_permissions(m.permissions()).ok();
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Make `copy` (a folder) match `src` file by file, copying what is missing or of the wrong size, then check
/// size and sha256 of every file (copying a mismatching file once more when `fix`). Each file's sha256.
fn sync_and_check(src: &Path, copy: &Path, fix: bool) -> Result<Vec<(String, Value)>, String> {
    let files = walk(src)?;
    let mut out = Vec::new();
    for rel in &files {
        let (s, d) = (src.join(rel), copy.join(rel));
        let sm = std::fs::symlink_metadata(&s).map_err(|e| format!("{}: {e}", s.display()))?;
        let name = rel.to_string_lossy().into_owned();
        if sm.file_type().is_symlink() {
            let target = std::fs::read_link(&s).map_err(|e| format!("{}: {e}", s.display()))?;
            if std::fs::read_link(&d).ok().as_ref() != Some(&target) {
                if !fix {
                    return Err(format!("{}: symlink differs", d.display()));
                }
                std::fs::remove_file(&d).ok();
                std::os::unix::fs::symlink(&target, &d).map_err(|e| format!("{}: {e}", d.display()))?;
            }
            out.push((name, json!({"symlink": target.to_string_lossy()})));
            continue;
        }
        if !sm.is_file() {
            return Err(format!("{}: not a regular file, folder or symlink", s.display()));
        }
        if let Some(parent) = d.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let have = std::fs::symlink_metadata(&d).ok().filter(|m| m.is_file()).map(|m| m.len());
        let mut src_hash = None;
        if have != Some(sm.len()) {
            if !fix {
                return Err(format!("{}: missing or of the wrong size", d.display()));
            }
            src_hash = Some(copy_hashed(&s, &d).map_err(|e| format!("copying {}: {e}", s.display()))?);
        }
        let src_hash = match src_hash {
            Some(h) => h,
            None => sha256_file(&s).map_err(|e| format!("{}: {e}", s.display()))?,
        };
        let mut ok = check(&d, sm.len(), &src_hash);
        if !ok && fix {
            let again = copy_hashed(&s, &d).map_err(|e| format!("copying {}: {e}", s.display()))?;
            ok = again == src_hash && check(&d, sm.len(), &src_hash);
        }
        if !ok {
            return Err(format!("{}: size or sha256 differs from the image after copying", d.display()));
        }
        out.push((name, json!(src_hash)));
    }
    // Nothing extra in the copy (a file the source no longer has would make the archive differ from it).
    let extra: Vec<_> = walk(copy)?.into_iter().filter(|r| !files.contains(r)).collect();
    if let Some(r) = extra.first() {
        if !fix {
            return Err(format!("{}: not in the image", copy.join(r).display()));
        }
        for r in &extra {
            std::fs::remove_file(copy.join(r)).ok();
        }
    }
    Ok(out)
}

fn check(p: &Path, len: u64, hash: &str) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.len() == len) && sha256_file(p).is_ok_and(|h| h == hash)
}

fn fsync_dir(p: &Path) {
    if let Ok(f) = std::fs::File::open(p) {
        f.sync_all().ok();
    }
}

/// The move (module comment). Each file's sha256 (relative path -> hash).
fn archive(src: &Path, dest: &Path, hidden: &Path) -> Result<Vec<(String, Value)>, String> {
    let partial = partial_of(dest);
    let files = if std::fs::symlink_metadata(dest).is_ok() {
        // Renamed into place before a restart, the source not yet gone: check again, change nothing.
        sync_and_check(src, dest, false).map_err(|e| format!("{} exists and differs from the image ({e}); move it away to archive again", dest.display()))?
    } else {
        room(src, dest, &partial)?;
        std::fs::create_dir_all(&partial).map_err(|e| format!("{}: {e}", partial.display()))?;
        let files = sync_and_check(src, &partial, true)?;
        std::fs::rename(&partial, dest).map_err(|e| format!("renaming {} into place: {e}", partial.display()))?;
        if let Some(p) = dest.parent() {
            fsync_dir(p);
        }
        files
    };
    if std::fs::symlink_metadata(hidden).is_ok() {
        std::fs::remove_dir_all(hidden).map_err(|e| format!("{}: {e}", hidden.display()))?;
    }
    std::fs::rename(src, hidden).map_err(|e| format!("archived to {}, but renaming the image away failed: {e}", dest.display()))?;
    std::fs::remove_dir_all(hidden).map_err(|e| format!("archived to {}, but deleting {} failed: {e}", dest.display(), hidden.display()))?;
    Ok(files)
}

/// An exclusive lock on a file (flock), released when dropped.
struct Lock(#[allow(dead_code)] std::fs::File);

impl Lock {
    fn take(p: &Path) -> Result<Lock, String> {
        use std::os::unix::io::AsRawFd;
        let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(p).map_err(|e| format!("{}: {e}", p.display()))?;
        // SAFETY: flock on a file descriptor we own.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err("being archived by another process".into());
        }
        Ok(Lock(f))
    }
}

/// Every image folder under `images`, sorted. (Archive: leftover images/.<capture>.archived folders whose copy
/// is in place are deleted first, when applying.)
pub fn sweep(images: &Path, runs: &Path, policy: &Policy, apply: bool) -> Vec<Value> {
    let all: Vec<String> = std::fs::read_dir(images)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    if apply && policy.mode == Mode::Archive {
        for n in &all {
            if let Some(c) = n.strip_prefix('.').and_then(|n| n.strip_suffix(".archived"))
                && !c.is_empty()
                && !images.join(c).exists()
            {
                cleanup_hidden(images, c, &policy.archive_to);
            }
        }
    }
    let mut names: Vec<&String> = all.iter().filter(|n| !n.starts_with('.')).collect();
    names.sort();
    names.iter().map(|n| apply_one(images, runs, n, policy, apply)).collect()
}

/// A done deletion or move, on stderr; a move is also an `archived` notification.
fn report(r: &Value) {
    let cap = crate::tmdb::show(&r["capture"]);
    if r["deleted"] == true {
        eprintln!("retention: deleted {cap} ({} bytes)", r["bytes"]);
    } else if r["archived"] == true {
        let to = crate::tmdb::show(&r["to"]);
        eprintln!("retention: archived {cap} to {to} ({} bytes, {} files checked)", r["bytes"], r["files"]);
        crate::pipeline::notify_simple(
            crate::notify::Kind::Archived,
            format!("Archived {cap} to {to} ({}, {} files, sha256 checked).", gb(r["bytes"].as_u64().unwrap_or(0)), r["files"]),
            r["capture"].as_str(),
            None,
        );
    } else if let Some(e) = r.get("error") {
        eprintln!("retention: could not delete or archive {cap}: {}", crate::tmdb::show(e));
    }
}

/// After `process` filed a disc: delete its image if the mode is after_filing, or archive it if the mode is
/// archive with no wait.
pub fn after_filing(capture: &str) {
    let cfg = config::get();
    let policy = Policy::configured();
    let now = policy.mode == Mode::AfterFiling || (policy.mode == Mode::Archive && policy.days == 0);
    if !now {
        return;
    }
    let r = apply_one(&cfg.paths.images, &cfg.paths.runs, capture, &policy, true);
    if r["deleted"] == true || r["archived"] == true || r.get("error").is_some() {
        report(&r);
    } else {
        eprintln!("retention: kept {capture}: {}", r.get("kept").map(crate::tmdb::show).unwrap_or_default());
    }
}

/// The watcher's hourly sweep (after_filing too, to catch discs filed by hand or before the setting was turned on).
pub fn sweep_configured() {
    let cfg = config::get();
    let policy = Policy::configured();
    if policy.mode == Mode::Never {
        return;
    }
    for r in sweep(&cfg.paths.images, &cfg.paths.runs, &policy, true) {
        report(&r);
    }
}

pub fn cli(args: &[String]) -> anyhow::Result<()> {
    let cfg = config::get();
    let apply = args.iter().any(|a| a == "--apply");
    if let Some(a) = args.iter().find(|a| *a != "--apply") {
        anyhow::bail!("usage: disc-ripper retention [--apply]  (unknown argument {a})");
    }
    let policy = Policy::configured();
    let out = sweep(&cfg.paths.images, &cfg.paths.runs, &policy, apply);
    if apply {
        for r in out.iter().filter(|r| r["archived"] == true) {
            report(r);
        }
    }
    let mut top = json!({"mode": policy.mode, "days": policy.days, "apply": apply, "images": out});
    if policy.mode == Mode::Archive {
        top["archive_to"] = json!(policy.archive_to.display().to_string());
    }
    println!("{}", serde_json::to_string_pretty(&top)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn setup(name: &str, result: Value, summary: Option<Value>) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let img = d.path().join("images").join(name);
        fs::create_dir_all(&img).unwrap();
        fs::write(img.join("disc.iso"), vec![0u8; 4096]).unwrap();
        if let Some(s) = summary {
            fs::write(img.join("summary.json"), s.to_string()).unwrap();
        }
        let run = d.path().join("runs").join(name);
        fs::create_dir_all(&run).unwrap();
        if !result.is_null() {
            fs::write(run.join("result.json"), result.to_string()).unwrap();
        }
        d
    }

    fn clean() -> Option<Value> {
        Some(json!({"last": {"rescued_bytes": 4096, "unread_bytes": 0, "bad_areas": 0}}))
    }

    fn filed(at: &str) -> Value {
        json!({"capture": "X", "filed": true, "hold": null, "finished": at})
    }

    fn pol(mode: Mode, days: u64, to: &str) -> Policy {
        Policy { mode, days, archive_to: PathBuf::from(to) }
    }

    fn v(d: &tempfile::TempDir, mode: Mode, days: u64, now: &str) -> Result<(), String> {
        let now = chrono::DateTime::parse_from_rfc3339(now).unwrap().with_timezone(&chrono::Utc);
        verdict(&d.path().join("images"), &d.path().join("runs"), "X", mode, days, now)
    }

    #[test]
    fn filed_clean_capture_goes() {
        let d = setup("X", filed("2026-12-01T10:00:00+00:00"), clean());
        assert_eq!(v(&d, Mode::AfterFiling, 7, "2026-12-01T10:00:01+00:00"), Ok(()));
        assert!(v(&d, Mode::Never, 7, "2027-01-01T00:00:00+00:00").is_err());
        let r = v(&d, Mode::AfterDays, 7, "2026-12-08T09:59:59+00:00");
        assert!(r.unwrap_err().starts_with("kept until 2026-12-08T10:00:00"));
        assert_eq!(v(&d, Mode::AfterDays, 7, "2026-12-08T10:00:00+00:00"), Ok(()));
        assert_eq!(v(&d, Mode::AfterDays, 0, "2026-12-01T10:00:00+00:00"), Ok(()));

        let images = d.path().join("images");
        let runs = d.path().join("runs");
        let dry = apply_one(&images, &runs, "X", &pol(Mode::AfterFiling, 7, ""), false);
        assert_eq!(dry["would_delete"], true);
        assert!(dry["bytes"].as_u64().unwrap() >= 4096);
        assert!(images.join("X").exists());
        let r = apply_one(&images, &runs, "X", &pol(Mode::AfterFiling, 7, ""), true);
        assert_eq!(r["deleted"], true);
        assert!(!images.join("X").exists());
        assert!(runs.join("X/retention.json").exists());
    }

    #[test]
    fn held_failed_damaged_and_unfinished_stay() {
        let now = "2027-06-01T00:00:00+00:00";
        let held = json!({"filed": false, "hold": [{"kind": "low_confidence", "message": "m"}], "finished": "2026-12-01T10:00:00+00:00"});
        assert_eq!(v(&setup("X", held, clean()), Mode::AfterFiling, 0, now), Err("not filed".into()));
        let odd = json!({"filed": true, "hold": [{"kind": "x"}], "finished": "2026-12-01T10:00:00+00:00"});
        assert_eq!(v(&setup("X", odd, clean()), Mode::AfterFiling, 0, now), Err("held".into()));
        // A failed process writes no result.json.
        assert!(v(&setup("X", Value::Null, clean()), Mode::AfterFiling, 0, now).unwrap_err().contains("no result.json"));
        let bad = Some(json!({"last": {"unread_bytes": 2048, "bad_areas": 1}}));
        assert_eq!(v(&setup("X", filed("2026-12-01T10:00:00+00:00"), bad), Mode::AfterDays, 0, now), Err("2048 bytes were never read".into()));
        let errs = Some(json!({"last": {"unread_bytes": 0, "errors": ["makemkvcon exit 1"]}}));
        assert!(v(&setup("X", filed("2026-12-01T10:00:00+00:00"), errs), Mode::AfterFiling, 0, now).is_err());
        assert!(v(&setup("X", filed("2026-12-01T10:00:00+00:00"), None), Mode::AfterFiling, 0, now).unwrap_err().contains("summary.json"));
        let unknown = Some(json!({"last": {}}));
        assert!(v(&setup("X", filed("2026-12-01T10:00:00+00:00"), unknown), Mode::AfterFiling, 0, now).is_err());
    }

    /// A filed capture queued again (or mid-stage) keeps its image until identify and rip are past.
    #[test]
    fn queued_captures_stay() {
        let d = setup("X", filed("2026-12-01T10:00:00+00:00"), clean());
        let q = d.path().join("runs/X/queue.json");
        let entry = |state: &str| json!({"capture": "X", "state": state, "seq": 1, "queued": "2026-12-02T00:00:00+00:00", "since": "2026-12-02T00:00:00+00:00"}).to_string();
        for st in ["queued", "finishing", "identifying", "ripping", "reviewing"] {
            fs::write(&q, entry(st)).unwrap();
            assert_eq!(v(&d, Mode::AfterFiling, 0, "2027-01-01T00:00:00+00:00"), Err(format!("in the processing queue ({st})")));
        }
        for st in ["filing", "done", "held", "failed"] {
            fs::write(&q, entry(st)).unwrap();
            assert_eq!(v(&d, Mode::AfterFiling, 0, "2027-01-01T00:00:00+00:00"), Ok(()), "{st}");
        }
    }

    /// Command hooks still pending, or the last run of one failed: the image stays (dr-aro).
    #[test]
    fn hooks_pending_or_failed_keep_the_image() {
        let d = setup("X", filed("2026-12-01T10:00:00+00:00"), clean());
        let h = d.path().join("runs/X/hooks.json");
        let now = "2027-01-01T00:00:00+00:00";
        fs::write(&h, json!({"pending": [{"id": "1", "event": {"event": "filed", "capture": "X"}}]}).to_string()).unwrap();
        assert!(v(&d, Mode::AfterFiling, 0, now).unwrap_err().contains("still to run"));
        assert!(v(&d, Mode::Archive, 0, now).unwrap_err().contains("still to run"));
        fs::write(&h, json!({"pending": [], "keep_image": true}).to_string()).unwrap();
        assert!(v(&d, Mode::AfterDays, 7, now).unwrap_err().contains("hook failed"));
        fs::write(&h, json!({"pending": [], "keep_image": false}).to_string()).unwrap();
        assert_eq!(v(&d, Mode::AfterFiling, 0, now), Ok(()));
    }

    #[test]
    fn only_real_folders_under_images() {
        let d = setup("X", filed("2026-12-01T10:00:00+00:00"), clean());
        let images = d.path().join("images");
        let runs = d.path().join("runs");
        let now = chrono::Utc::now();
        for bad in ["", "..", ".X", "a/b"] {
            assert!(verdict(&images, &runs, bad, Mode::AfterFiling, 0, now).is_err(), "{bad:?}");
        }
        // A symlink to a filed capture is not followed.
        fs::create_dir_all(runs.join("L")).unwrap();
        fs::copy(runs.join("X/result.json"), runs.join("L/result.json")).unwrap();
        std::os::unix::fs::symlink(images.join("X"), images.join("L")).unwrap();
        assert!(verdict(&images, &runs, "L", Mode::AfterFiling, 0, now).unwrap_err().contains("symlink"));
        let all = sweep(&images, &runs, &pol(Mode::AfterFiling, 0, ""), true);
        assert_eq!(all.len(), 2);
        assert!(images.join("X").symlink_metadata().is_err());
        assert!(images.join("L").symlink_metadata().is_ok());
    }

    /// A filed capture with a nested titles/ folder, archived into <d>/archive.
    fn archive_setup() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, Policy) {
        let d = setup("X", filed("2026-12-01T10:00:00+00:00"), clean());
        let images = d.path().join("images");
        let runs = d.path().join("runs");
        fs::create_dir_all(images.join("X/titles")).unwrap();
        fs::write(images.join("X/titles/t00.mkv"), (0..300_000u32).map(|i| (i % 251) as u8).collect::<Vec<u8>>()).unwrap();
        let to = d.path().join("archive");
        fs::create_dir_all(&to).unwrap();
        let p = Policy { mode: Mode::Archive, days: 0, archive_to: to.clone() };
        (d, images, runs, to, p)
    }

    #[test]
    fn archive_moves_and_checks_every_file() {
        let (_d, images, runs, to, p) = archive_setup();
        let want = sha256_file(&images.join("X/titles/t00.mkv")).unwrap();
        let dry = apply_one(&images, &runs, "X", &p, false);
        assert_eq!(dry["would_archive"], true, "{dry}");
        assert!(dry.get("would_fail").is_none(), "{dry}");
        assert!(images.join("X").exists() && !to.join("X").exists());

        let r = apply_one(&images, &runs, "X", &p, true);
        assert_eq!(r["archived"], true, "{r}");
        assert_eq!(r["files"], 3);
        assert!(!images.join("X").exists());
        assert!(!images.join(".X.archived").exists());
        assert!(!to.join("X.partial").exists());
        assert_eq!(fs::read(to.join("X/disc.iso")).unwrap(), vec![0u8; 4096]);
        assert_eq!(sha256_file(&to.join("X/titles/t00.mkv")).unwrap(), want);
        let rec: Value = serde_json::from_str(&fs::read_to_string(runs.join("X/retention.json")).unwrap()).unwrap();
        assert_eq!(rec["archived"], true);
        assert_eq!(rec["sha256"]["titles/t00.mkv"], json!(want));
        // Gone from images: the next sweep keeps nothing to do.
        assert!(sweep(&images, &runs, &p, true).is_empty());
    }

    #[test]
    fn archive_waits_days_and_keeps_held() {
        let (d, images, runs, _to, mut p) = archive_setup();
        p.days = 3;
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-02T00:00:00+00:00").unwrap().with_timezone(&chrono::Utc);
        assert!(verdict(&images, &runs, "X", Mode::Archive, 3, now).unwrap_err().starts_with("kept until 2026-12-04T10:00:00"));
        let held = json!({"filed": false, "hold": [{"kind": "low_confidence"}], "finished": "2026-12-01T10:00:00+00:00"});
        fs::write(runs.join("X/result.json"), held.to_string()).unwrap();
        let r = apply_one(&images, &runs, "X", &Policy { days: 0, ..p }, true);
        assert_eq!(r["kept"], "not filed");
        assert!(images.join("X/disc.iso").exists());
        drop(d);
    }

    #[test]
    fn archive_refuses_unmounted_or_inside() {
        let (d, images, runs, _to, p) = archive_setup();
        let gone = Policy { archive_to: d.path().join("nas"), ..p.clone() };
        let r = apply_one(&images, &runs, "X", &gone, true);
        assert!(r["kept"].as_str().unwrap().contains("does not exist (not mounted?)"), "{r}");
        assert!(!d.path().join("nas").exists(), "an unmounted share is not created");
        let unset = Policy { archive_to: PathBuf::new(), ..p.clone() };
        assert!(apply_one(&images, &runs, "X", &unset, true)["kept"].as_str().unwrap().contains("not set"));
        let same = Policy { archive_to: images.clone(), ..p.clone() };
        assert!(apply_one(&images, &runs, "X", &same, true)["kept"].as_str().unwrap().contains("images folder"));
        assert!(images.join("X/disc.iso").exists());
    }

    /// Too little room: refused before copying. (Needs more than the free space of the tempdir's disk.)
    #[test]
    fn archive_refuses_without_room() {
        let (_d, images, runs, to, p) = archive_setup();
        let free = crate::capture::free_bytes(&to).unwrap();
        // A sparse file larger than the free space: costs no disk.
        let f = fs::File::create(images.join("X/big.bin")).unwrap();
        f.set_len(free + (2u64 << 30)).unwrap();
        let dry = apply_one(&images, &runs, "X", &p, false);
        assert!(dry["would_fail"].as_str().unwrap().contains("free, the move needs"), "{dry}");
        let r = apply_one(&images, &runs, "X", &p, true);
        assert!(r["error"].as_str().unwrap().contains("free, the move needs"), "{r}");
        assert!(!to.join("X.partial").exists() && !to.join("X").exists());
        assert!(images.join("X/disc.iso").exists());
    }

    /// A restart mid-copy: the partial folder has one file whole, one truncated, one corrupt of the right size,
    /// and a stray file. The move carries on and the result matches the image.
    #[test]
    fn archive_resumes_a_partial_copy() {
        let (_d, images, runs, to, p) = archive_setup();
        let part = to.join("X.partial");
        fs::create_dir_all(part.join("titles")).unwrap();
        fs::copy(images.join("X/disc.iso"), part.join("disc.iso")).unwrap();
        fs::write(part.join("titles/t00.mkv"), b"short").unwrap();
        let mut bad = fs::read(images.join("X/summary.json")).unwrap();
        bad[0] ^= 0xff;
        fs::write(part.join("summary.json"), bad).unwrap();
        fs::write(part.join("stray"), b"x").unwrap();
        let r = apply_one(&images, &runs, "X", &p, true);
        assert_eq!(r["archived"], true, "{r}");
        assert!(!to.join("X/stray").exists());
        assert!(!part.exists());
        let rec: Value = serde_json::from_str(&fs::read_to_string(runs.join("X/retention.json")).unwrap()).unwrap();
        for (name, h) in rec["sha256"].as_object().unwrap() {
            assert_eq!(&json!(sha256_file(&to.join("X").join(name)).unwrap()), h, "{name}");
        }
    }

    /// A restart after the rename into place: the copy is checked again and the source then deleted; a copy that
    /// differs is left alone with the source kept.
    #[test]
    fn archive_finishes_after_rename_or_refuses_a_different_copy() {
        let (_d, images, runs, to, p) = archive_setup();
        let dest = to.join("X");
        fs::create_dir_all(dest.join("titles")).unwrap();
        for f in ["disc.iso", "summary.json", "titles/t00.mkv"] {
            fs::copy(images.join("X").join(f), dest.join(f)).unwrap();
        }
        fs::write(dest.join("titles/t00.mkv"), vec![1u8; 300_000]).unwrap();
        let r = apply_one(&images, &runs, "X", &p, true);
        assert!(r["error"].as_str().unwrap().contains("differs from the image"), "{r}");
        assert!(images.join("X/disc.iso").exists());
        fs::copy(images.join("X/titles/t00.mkv"), dest.join("titles/t00.mkv")).unwrap();
        let r = apply_one(&images, &runs, "X", &p, true);
        assert_eq!(r["archived"], true, "{r}");
        assert!(!images.join("X").exists());
    }

    /// A restart while the source was being deleted: the hidden leftover goes once its archive copy is there.
    #[test]
    fn archive_cleans_a_leftover_source() {
        let (_d, images, runs, to, p) = archive_setup();
        fs::create_dir_all(to.join("X")).unwrap();
        fs::rename(images.join("X"), images.join(".X.archived")).unwrap();
        let out = sweep(&images, &runs, &p, true);
        assert!(out.is_empty());
        assert!(!images.join(".X.archived").exists());
        // Without the archive copy it stays.
        fs::create_dir_all(images.join(".Y.archived")).unwrap();
        sweep(&images, &runs, &p, true);
        assert!(images.join(".Y.archived").exists());
    }

    #[test]
    fn archive_lock_is_exclusive() {
        let (_d, images, runs, _to, p) = archive_setup();
        let _held = Lock::take(&runs.join("X/archive.lock")).unwrap();
        let r = apply_one(&images, &runs, "X", &p, true);
        assert_eq!(r["kept"], "being archived by another process");
        assert!(images.join("X/disc.iso").exists());
    }

    #[test]
    fn archive_days_default_to_zero() {
        let r: config::Retention = toml::from_str("mode = \"archive\"\narchive_to = \"/archive\"").unwrap();
        assert_eq!(r.days(), 0);
        let r: config::Retention = toml::from_str("mode = \"after_days\"").unwrap();
        assert_eq!(r.days(), 7);
        let r: config::Retention = toml::from_str("mode = \"archive\"\ndays = 2").unwrap();
        assert_eq!(r.days(), 2);
    }
}
