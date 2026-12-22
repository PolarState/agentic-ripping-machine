//! Capture a disc from the drive into an image folder; everything after reads the image. (owner: capture worker)
//!
//! DVD: CSS authentication through libdvdcss (its key cache is written into the image folder), then ddrescue:
//! pass 1 copies everything readable, skipping slow stretches so the healthy part comes first; pass 2 retries
//! what is left. A DVD image is still CSS-scrambled; dvdcss/ holds the keys every later reader needs. Before the
//! eject, check_navs compares every NAV pack's own address with where it lies (src/navcheck.rs): stretches holding
//! other sectors' data are marked unread in disc.map and read again; while any is left the capture is not verified.
//!
//! Blu-ray: first discatt.dat, the file in which MakeMKV keeps the disc's AACS Volume ID (only the drive gives it
//! out; with it a raw image can be decrypted offline). Then the same ddrescue passes, the drive in LibreDrive mode
//! so bus encryption is off. Before the eject, verify_and_repair decrypts the image offline into titles/ (which
//! checks every stream block against the disc's content hash table) and re-reads from the drive what fails.
//!
//! The folder <images>/<LABEL>-<YYYYMMDD>-<HHMM>/ gets disc.json (label, UUID, size) at once, pass1.json when the
//! image is readable (the identifier can start), and summary.json when the capture is finished.
//!
//! The same disc inserted again (same label, UUID and size; either drive) continues the capture that left sectors
//! unread instead of starting a new folder (capture.resume): another drive often reads a worn disc better.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use serde_json::{Value, json};

use crate::ddrescue::{self, SECTOR, StopRules};
use crate::drive::{self, Kind};
use crate::{config, makemkv, navcheck, udf, util};

const GIB: u64 = 1 << 30;
const DISCATT_WAIT: Duration = Duration::from_secs(300);
/// Blu-ray titles shorter than this are not decrypted.
pub const BD_MIN_TITLE_S: u32 = 60;
/// Re-reads go in chunks of this many sectors.
const REPAIR_CHUNK: u64 = 32;
/// Sectors in a DVD ECC block: a stretch the NAV pack check found is re-read in reads of this size.
const ECC_SECTORS: u64 = 16;
/// Free space left over after a Blu-ray decrypt (the disk must not fill to the last byte).
const SPACE_MARGIN: u64 = 2 * GIB;

/// Free space a capture needs: DVD the image; Blu-ray disc.iso, the unpacked files and titles/.
fn min_free(kind: Kind) -> u64 {
    let c = &config::get().capture;
    if kind == Kind::Bluray { c.min_free_gb_bluray * GIB } else { c.min_free_gb_dvd * GIB }
}

/// A label made safe for a folder name.
pub fn safe(name: &str) -> String {
    let mut s = String::new();
    let mut gap = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            s.push(c);
            gap = false;
        } else if !gap {
            s.push('_');
            gap = true;
        }
    }
    let s = s.trim_matches('_');
    if s.is_empty() { "nolabel".into() } else { s.into() }
}

/// Write JSON with one-space indent (as the Python wrote it).
pub fn write_json(path: &Path, v: &impl serde::Serialize) -> anyhow::Result<()> {
    let mut buf = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, serde_json::ser::PrettyFormatter::with_indent(b" "));
    v.serialize(&mut ser)?;
    fs::write(path, buf).with_context(|| format!("{}", path.display()))
}

fn read_json(path: &Path) -> anyhow::Result<Value> {
    let t = fs::read_to_string(path).with_context(|| format!("{}", path.display()))?;
    Ok(serde_json::from_str(&t)?)
}

pub(crate) fn free_bytes(dir: &Path) -> anyhow::Result<u64> {
    let c = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes())?;
    // SAFETY: statvfs fills the zeroed struct for a valid C path.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        bail!("statvfs {}: {}", dir.display(), std::io::Error::last_os_error());
    }
    Ok(st.f_bavail * st.f_frsize)
}

/// The filesystem a path is on (its nearest existing ancestor's).
pub(crate) fn device_of(p: &Path) -> anyhow::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let mut q = p;
    loop {
        if let Ok(m) = fs::metadata(q) {
            return Ok(m.dev());
        }
        q = q.parent().ok_or_else(|| anyhow!("{}: no such folder", p.display()))?;
    }
}

/// The nearest existing ancestor of `p` (statvfs needs an existing path).
pub(crate) fn existing(p: &Path) -> &Path {
    let mut q = p;
    while !q.exists() {
        match q.parent() {
            Some(x) => q = x,
            None => break,
        }
    }
    q
}

/// Where a Blu-ray capture is unpacked before the decrypt: <paths.scratch>/<capture>.unpack, or .unpack in it.
pub fn work_dir(out: &Path) -> PathBuf {
    let scratch = &config::get().paths.scratch;
    if scratch.as_os_str().is_empty() {
        out.join(".unpack")
    } else {
        scratch.join(format!("{}.unpack", out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()))
    }
}

/// What does not fit: `needs` are (folder, bytes, what for); needs on one filesystem add up, and each filesystem
/// must keep SPACE_MARGIN free. `stat` gives a folder's (filesystem id, free bytes). None: everything fits.
fn space_shortfall(needs: &[(&Path, u64, &str)], stat: impl Fn(&Path) -> anyhow::Result<(u64, u64)>) -> anyhow::Result<Option<String>> {
    let mut by_fs: Vec<(u64, u64, u64, &Path, Vec<String>)> = Vec::new(); // (fs, free, need, folder, parts)
    for &(p, bytes, what) in needs {
        let (dev, free) = stat(p)?;
        let part = format!("{what} {:.1} GB", bytes as f64 / 1e9);
        match by_fs.iter_mut().find(|x| x.0 == dev) {
            Some(x) => {
                x.2 += bytes;
                x.4.push(part);
            }
            None => by_fs.push((dev, free, bytes, p, vec![part])),
        }
    }
    for (_, free, need, p, parts) in by_fs {
        if free < need + SPACE_MARGIN {
            return Ok(Some(format!(
                "not enough space to decrypt the disc: {} has {:.1} GB free, needs {:.1} GB ({} + {} GB margin)",
                p.display(),
                free as f64 / 1e9,
                (need + SPACE_MARGIN) as f64 / 1e9,
                parts.join(" + "),
                SPACE_MARGIN / GIB
            )));
        }
    }
    Ok(None)
}

/// Fail before writing when the needs do not fit (see space_shortfall).
fn check_space(needs: &[(&Path, u64, &str)]) -> anyhow::Result<()> {
    let stat = |p: &Path| -> anyhow::Result<(u64, u64)> { Ok((device_of(p)?, free_bytes(existing(p))?)) };
    match space_shortfall(needs, stat)? {
        Some(msg) => bail!("{msg}; free space there, or set paths.scratch to unpack the disc on another disk"),
        None => Ok(()),
    }
}

/// Bytes the titles MakeMKV will write (TINFO 11 of each listed title, or of `only`, by MakeMKV index).
fn titles_bytes(info: &str, only: Option<&[u32]>) -> u64 {
    makemkv::titles(info).iter().filter(|t| only.is_none_or(|o| o.contains(&t.makemkv_index))).filter_map(|t| t.bytes).sum()
}

/// Why a Blu-ray decrypt result (summary.json runs[-1].backup) does not verify the capture: the decrypt failed
/// (`error`: e.g. not enough space, MakeMKV did not run), or MakeMKV could not write titles (`write_errors`: a
/// full disk). Content hash failures are not in this: they are the disc's, re-read while it is in the drive and
/// reported in last.errors. None: the decrypt checked every title it could read.
pub fn unverified(b: &Value) -> Option<String> {
    if let Some(e) = b.get("error").and_then(Value::as_str) {
        return Some(format!("the decrypt failed: {e}"));
    }
    // captures decrypted before write_errors was recorded: the same messages are among `errors`
    let w: Vec<&str> = match b.get("write_errors").and_then(Value::as_array) {
        Some(w) => w.iter().filter_map(Value::as_str).collect(),
        None => b.get("errors").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).filter(|e| makemkv::is_write_error(e)).collect(),
    };
    let first = *w.first()?;
    let failed = b.get("failed_titles").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
    Some(format!("MakeMKV could not write {failed} title(s) ({} write errors, first: {first})", w.len()))
}

fn log_line(log: &mut File, s: &str) {
    writeln!(log, "\n== {} {s}", util::now()).ok();
    log.flush().ok();
}

fn rules_pass1() -> StopRules {
    let c = &config::get().capture;
    StopRules {
        timeout: None,
        stall: Duration::from_secs(c.stall_s),
        diminish: Some((Duration::from_secs(c.pass1_diminish_s), c.pass1_diminish_bytes)),
        after_first_sweep: true,
    }
}

fn rules_pass2(retry_minutes: u64) -> StopRules {
    let c = &config::get().capture;
    StopRules {
        timeout: (retry_minutes > 0).then(|| Duration::from_secs(retry_minutes * 60)),
        stall: Duration::from_secs(c.stall_s),
        diminish: Some((Duration::from_secs(c.pass2_diminish_s), c.pass2_diminish_bytes)),
        after_first_sweep: false,
    }
}

/// Pass 1 (if anything is untried) and pass 2 (unless pass 1 ended for diminishing returns). `on_pass1` runs
/// between them. Results go into `res` as pass1, pass2 and map.
fn ddrescue_passes(
    dev: &str,
    out: &Path,
    log: &mut File,
    retry_minutes: u64,
    res: &mut serde_json::Map<String, Value>,
    on_pass1: impl FnOnce(&ddrescue::MapStats) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let c = &config::get().capture;
    let (iso, mapf) = (out.join("disc.iso"), out.join("disc.map"));
    let untried = !mapf.exists() || ddrescue::map_stats(&mapf).map(|s| s.by_status.untried > 0).unwrap_or(true);
    let mut diminishing = false;
    if untried {
        let args = ["-n".to_string(), "-a".into(), c.min_read_rate.to_string()];
        let r = ddrescue::run(dev, &iso, &mapf, &args, log, &rules_pass1())?;
        diminishing = r.stopped_for("diminishing");
        res.insert("pass1".into(), serde_json::to_value(&r)?);
    }
    on_pass1(&ddrescue::map_stats(&mapf)?)?;
    if diminishing {
        res.insert("pass2".into(), json!({"skipped": "pass 1 stopped for diminishing returns"}));
    } else {
        let args = ["-r".to_string(), c.retries.to_string()];
        let r = ddrescue::run(dev, &iso, &mapf, &args, log, &rules_pass2(retry_minutes))?;
        res.insert("pass2".into(), serde_json::to_value(&r)?);
    }
    res.insert("map".into(), serde_json::to_value(ddrescue::map_stats(&mapf)?)?);
    Ok(())
}

// ---------------------------------------------------------------- DVD

/// Open the disc through libdvdcss: that authenticates the drive (it then serves sectors to plain reads) and writes
/// the title keys into the image's own key cache.
fn css_auth(dev: &str, out: &Path, log: &mut File) -> anyhow::Result<Value> {
    let keys = out.join("dvdcss");
    fs::create_dir_all(&keys)?;
    let t0 = Instant::now();
    let r = util::run(
        Command::new("lsdvd").args(["-a", "-s", dev]).env("DVDCSS_CACHE", &keys).env("DVDCSS_VERBOSE", "2"),
        Some(Duration::from_secs(600)),
    )?;
    let code = r.status.code().unwrap_or(-1);
    let secs = t0.elapsed().as_secs();
    let stderr = util::lossy(&r.stderr);
    writeln!(log, "\n== {} lsdvd (CSS authentication, exit {code}, {secs} s)\n{}", util::now(), util::tail(&stderr, 20000))?;
    Ok(json!({"exit": code, "seconds": secs}))
}

fn capture_dvd(dev: &str, out: &Path, label: &str, log: &mut File, retry_minutes: u64) -> anyhow::Result<serde_json::Map<String, Value>> {
    let mut res = serde_json::Map::new();
    res.insert("auth".into(), css_auth(dev, out, log)?);
    ddrescue_passes(dev, out, log, retry_minutes, &mut res, |stats| {
        write_json(&out.join("pass1.json"), &json!({"label": label, "kind": "dvd", "finished": util::now(), "map": stats.brief()}))
    })?;
    if config::get().capture.nav_check {
        // before the eject: re-reads need the disc
        res.insert("nav_check".into(), check_navs(Some(dev), out, log, retry_minutes));
        res.insert("map".into(), serde_json::to_value(ddrescue::map_stats(&out.join("disc.map"))?)?);
    }
    Ok(res)
}

/// Mark stretches of the image unread in its ddrescue map (nothing without a map); the sectors marked.
fn mark_unread(out: &Path, stretches: &[navcheck::Stretch]) -> anyhow::Result<u64> {
    let mapf = out.join("disc.map");
    if !mapf.exists() {
        return Ok(0);
    }
    let areas: Vec<(u64, u64)> = stretches.iter().map(|s| (s.first_sector * SECTOR, (s.last_sector + 1) * SECTOR)).collect();
    let (text, marked) = ddrescue::mark_untried(&fs::read_to_string(&mapf)?, &areas)?;
    if marked > 0 {
        let tmp = out.join("disc.map.new");
        fs::write(&tmp, text)?;
        fs::rename(&tmp, &mapf)?;
    }
    Ok(marked / SECTOR)
}

/// Check the image's NAV packs; while the disc is in the drive (`dev`), read the stretches holding other sectors'
/// data again, one ECC block at a time, until none is left, a round leaves as much as before (the drive returns
/// the same again: another drive may not), or `repair_rounds` is reached. What is left stays marked unread in
/// disc.map, so the disc inserted again (in any drive) continues there. The result, with `error` when the check
/// itself failed, goes into summary.json (runs[-1].nav_check; see nav_unverified).
fn check_navs(dev: Option<&str>, out: &Path, log: &mut File, retry_minutes: u64) -> Value {
    let (iso, mapf) = (out.join("disc.iso"), out.join("disc.map"));
    let c = &config::get().capture;
    let mut rounds: Vec<Value> = Vec::new();
    let r = (|log: &mut File| -> anyhow::Result<navcheck::Report> {
        let mut r = navcheck::check(&iso)?;
        log_line(log, &format!("NAV pack check: {}", serde_json::to_string(&r)?));
        while let Some(dev) = dev {
            if r.misplaced.is_empty() || rounds.len() >= c.repair_rounds as usize || !mapf.exists() {
                break;
            }
            mark_unread(out, &r.misplaced)?;
            let args = ["-c".to_string(), ECC_SECTORS.to_string(), "-r".into(), c.retries.to_string()];
            let run = ddrescue::run(dev, &iso, &mapf, &args, log, &rules_pass2(retry_minutes))?;
            let next = navcheck::check(&iso)?;
            log_line(log, &format!("NAV pack check after a re-read: {}", serde_json::to_string(&next)?));
            rounds.push(json!({"misplaced_nav_packs": r.misplaced_nav_packs, "misplaced_sectors": r.misplaced_sectors, "misplaced": r.misplaced, "reread": run}));
            let better = next.misplaced_sectors < r.misplaced_sectors;
            r = next;
            if !better {
                break;
            }
        }
        mark_unread(out, &r.misplaced)?;
        Ok(r)
    })(log);
    let mut v = match r.and_then(|r| Ok(serde_json::to_value(r)?)) {
        Ok(v) => v,
        Err(e) => {
            log_line(log, &format!("NAV pack check failed: {e:#}"));
            json!({"error": format!("{e:#}")})
        }
    };
    v["rounds"] = json!(rounds);
    v
}

/// Why a DVD's NAV pack check (summary.json runs[-1].nav_check) does not verify the capture; None: every NAV pack
/// lies where its address says.
pub fn nav_unverified(n: &Value) -> Option<String> {
    if let Some(e) = n.get("error").and_then(Value::as_str) {
        return Some(format!("the NAV pack check failed: {e}"));
    }
    let list = n["misplaced"].as_array().filter(|l| !l.is_empty())?;
    let mut at: Vec<String> = list.iter().take(5).map(|s| format!("{}-{}", s["first_sector"], s["last_sector"])).collect();
    if list.len() > at.len() {
        at.push(format!("{} more", list.len() - at.len()));
    }
    Some(format!(
        "the drive returned other sectors' data without an error: {} of {} NAV packs carry another place's address, disc sectors {} are marked unread; insert the disc again, in another drive if there is one, to read them",
        n["misplaced_nav_packs"],
        n["nav_packs"],
        at.join(", ")
    ))
}

/// Put a DVD's NAV pack check result (None: capture.nav_check is off) into summary.json's `verified`, `unverified` and
/// last.errors. `verified` is true only when nothing is unread either; a DVD with only unread sectors has no
/// `verified`: it is processed as far as it was read. Returns why it is not verified.
fn mark_navs(s: &mut Value, n: Option<&Value>) -> Option<String> {
    let old = s["unverified"].as_str().map(String::from);
    if let Some(last) = s["last"].as_object_mut()
        && let Some(e) = last.get_mut("errors").and_then(Value::as_array_mut)
    {
        e.retain(|x| x.as_str() != old.as_deref());
        if e.is_empty() {
            last.remove("errors");
        }
    }
    let reason = n.and_then(nav_unverified);
    if reason.is_some() || (n.is_some() && s["last"]["unread_bytes"] == 0) {
        mark_verified(s, reason.as_deref());
    } else if let Some(o) = s.as_object_mut() {
        o.remove("verified");
        o.remove("unverified");
    }
    reason
}

/// The map's totals as summary.json keeps them under `last`.
fn last_totals(map: &Value) -> Value {
    json!({"rescued_bytes": map["rescued_bytes"], "unread_bytes": map["unread_bytes"], "bad_areas": map["bad_areas"]})
}

/// `finish` for a DVD: the NAV pack check, unless the capture has a clean one, re-reading from `dev` if given. For
/// images made before the check existed too.
fn finish_dvd(out: &Path, dev: Option<&str>, mut summary: Value) -> anyhow::Result<Option<Value>> {
    let _lock = lock_folder(out)?.ok_or_else(|| anyhow!("{}: a capture holds it", out.display()))?;
    let sf = out.join("summary.json");
    if !config::get().capture.nav_check {
        if summary.get("verified").is_some() {
            mark_navs(&mut summary, None);
            write_json(&sf, &summary)?;
        }
        return Ok(None);
    }
    let done = summary["runs"].as_array().and_then(|r| r.last()).map(|r| r["nav_check"].clone()).unwrap_or(Value::Null);
    if dev.is_none() && done.is_object() && nav_unverified(&done).is_none() {
        return Ok(Some(done));
    }
    let mut log = OpenOptions::new().create(true).append(true).open(out.join("capture.log"))?;
    if let Some(dev) = dev {
        let disc = read_json(&out.join("disc.json"))?;
        if !same_disc(&disc, &drive::disc_info(dev)) {
            bail!("the disc in {dev} is not the one {} was made from ({}, {})", out.display(), disc["ID_FS_LABEL"], disc["ID_FS_UUID"]);
        }
        css_auth(dev, out, &mut log)?;
    }
    let n = check_navs(dev, out, &mut log, config::get().capture.retry_minutes);
    if let Ok(m) = ddrescue::map_stats(&out.join("disc.map")) {
        let totals = last_totals(&serde_json::to_value(m)?);
        if !summary["last"].is_object() {
            summary["last"] = json!({});
        }
        summary["last"].as_object_mut().unwrap().extend(totals.as_object().unwrap().clone());
    }
    if let Some(run) = summary["runs"].as_array_mut().and_then(|r| r.last_mut()) {
        run["nav_check"] = n.clone();
    }
    let reason = mark_navs(&mut summary, Some(&n));
    write_json(&sf, &summary)?;
    match reason {
        Some(r) => bail!("capture {} is not verified: {r}", out.display()),
        None => Ok(Some(n)),
    }
}

// ---------------------------------------------------------------- Blu-ray: raw image + discatt.dat

/// The disc's discatt.dat: MakeMKV writes it (with the disc's Volume ID, which only the drive gives out) the moment
/// an encrypted backup starts. Start one, keep the file, stop the backup. Opening the disc this way also puts the
/// drive in LibreDrive mode, which turns bus encryption off for the raw read that follows.
fn grab_discatt(dev: &str, out: &Path, log: &mut File) -> anyhow::Result<Value> {
    let idx = makemkv::drive_index(dev)?;
    let tmp = out.join(".discatt-probe");
    fs::remove_dir_all(&tmp).ok();
    let t0 = Instant::now();
    let mut child = Command::new(util::makemkvcon())
        .args(["-r", "--noscan", "backup", &format!("disc:{idx}")])
        .arg(&tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| anyhow!("makemkvcon: {e}"))?;
    let mut pipe = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut b = Vec::new();
        pipe.read_to_end(&mut b).ok();
        b
    });
    let f = tmp.join("discatt.dat");
    let mut got = false;
    while t0.elapsed() < DISCATT_WAIT && child.try_wait()?.is_none() {
        if f.metadata().map(|m| m.len() > 0).unwrap_or(false) {
            std::thread::sleep(Duration::from_secs(3)); // let MakeMKV finish writing it
            got = true;
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    child.kill().ok();
    child.wait().ok();
    let stdout = util::lossy(&reader.join().unwrap_or_default());
    let libre = stdout.lines().find(|l| l.contains("LibreDrive")).map(|l| {
        makemkv::parse_msg(l).map(|m| m.message).unwrap_or_else(|| l.to_string()).chars().take(120).collect::<String>()
    });
    log_line(log, &format!("discatt.dat probe ({} s): {}", t0.elapsed().as_secs(), libre.as_deref().unwrap_or("None")));
    if got {
        fs::copy(&f, out.join("discatt.dat"))?;
    }
    fs::remove_dir_all(&tmp).ok();
    Ok(json!({"discatt": got, "libredrive": libre, "seconds": t0.elapsed().as_secs()}))
}

fn capture_bluray(dev: &str, out: &Path, log: &mut File, retry_minutes: u64) -> anyhow::Result<serde_json::Map<String, Value>> {
    let mut res = serde_json::Map::new();
    let d = grab_discatt(dev, out, log)?;
    let ok = d["discatt"] == true;
    res.insert("discatt".into(), d);
    if !ok {
        bail!("MakeMKV did not write discatt.dat: without it this Blu-ray image could not be decrypted");
    }
    ddrescue_passes(dev, out, log, retry_minutes, &mut res, |_| Ok(()))?;
    // before the eject: re-reads need the disc. A failed decrypt is recorded (capture then fails as unverified).
    let backup = verify_and_repair(Some(dev), out, log).unwrap_or_else(|e| {
        log_line(log, &format!("decrypt failed: {e:#}"));
        json!({"error": format!("{e:#}")})
    });
    res.insert("backup".into(), backup);
    Ok(res)
}

/// The size of disc.iso (what unpacking it takes at most).
fn disc_bytes(out: &Path) -> u64 {
    fs::metadata(out.join("disc.iso")).map(|m| m.len()).unwrap_or(0)
}

/// Unpack disc.iso into `work` (libudfread) with discatt.dat, or re-unpack only `files` (after a re-read).
fn unpack(out: &Path, work: &Path, files: Option<&[String]>) -> anyhow::Result<u64> {
    let iso = out.join("disc.iso");
    let x = match files {
        None => {
            fs::remove_dir_all(work).ok();
            let x = udf::extract(&iso, work, None, None)?;
            fs::copy(out.join("discatt.dat"), work.join("discatt.dat")).context("discatt.dat")?;
            x
        }
        Some(f) => udf::extract(&iso, work, Some(f), None)?,
    };
    Ok(x.bytes)
}

/// One offline decryption: what MakeMKV made and what failed.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Decrypt {
    pub exit: i32,
    pub seconds: u64,
    pub titles: usize,
    pub bytes: u64,
    pub errors: Vec<String>,
    pub failed_titles: Vec<u32>,
    /// MakeMKV's errors writing titles (a full disk): the capture is not verified.
    pub write_errors: Vec<String>,
    pub bad_spots: Vec<Spot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reread: Option<Reread>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct Spot {
    pub file: String,
    pub offset: u64,
}

/// From an unpacked disc.iso + discatt.dat (`work`), no drive: MakeMKV (which needs no drive to read a folder)
/// lists the titles into makemkv_info.txt and writes every title of BD_MIN_TITLE_S or more (or only
/// `only_titles`, by MakeMKV index), decrypted, into titles/ with titles/index.json (playlist number -> file).
/// It checks every stream block against the disc's content hash table, so damaged sectors show up as errors.
/// Without `work`, unpacks into a scratch folder (work_dir) first and removes it after. Before MakeMKV writes,
/// checks that the titles (by MakeMKV's sizes) fit in titles/ with SPACE_MARGIN to spare.
pub fn decrypt_offline(out: &Path, log: Option<&mut File>, work: Option<&Path>, only_titles: Option<&[u32]>) -> anyhow::Result<Decrypt> {
    let own = work.is_none();
    let work = work.map(Path::to_path_buf).unwrap_or_else(|| work_dir(out));
    let titles = out.join("titles");
    let t0 = Instant::now();
    let src = format!("file:{}", work.display());
    let body = || -> anyhow::Result<(String, Vec<(i32, String)>)> {
        if own {
            check_space(&[(&work, disc_bytes(out), "the unpacked disc")])?;
            unpack(out, &work, None)?;
        }
        match only_titles {
            None => {
                fs::remove_dir_all(&titles).ok();
                fs::create_dir_all(&titles)?;
                let info = makemkv::info(&work, BD_MIN_TITLE_S, Duration::from_secs(1800))?;
                fs::write(out.join("makemkv_info.txt"), &info)?;
                check_space(&[(&titles, titles_bytes(&info, None), "titles")])?;
                Ok((info, vec![makemkv::mkv(&src, "all", &titles, BD_MIN_TITLE_S)?]))
            }
            Some(only) => {
                let info = fs::read_to_string(out.join("makemkv_info.txt"))?;
                check_space(&[(&titles, titles_bytes(&info, Some(only)), "titles")])?;
                let runs = only.iter().map(|t| makemkv::mkv(&src, &t.to_string(), &titles, BD_MIN_TITLE_S)).collect::<anyhow::Result<_>>()?;
                Ok((info, runs))
            }
        }
    };
    let r = body();
    if own {
        fs::remove_dir_all(&work).ok();
    }
    let (info, runs) = r?;
    let msg_lines: String = runs.iter().flat_map(|(_, o)| o.lines()).filter(|l| l.starts_with("MSG:")).map(|l| format!("{l}\n")).collect();
    if let Some(log) = log {
        let which = only_titles.map(|o| format!("{o:?}")).unwrap_or_else(|| "all".into());
        writeln!(log, "\n== {} offline decrypt {which}\n{msg_lines}", util::now())?;
        log.flush()?;
    }
    let mut errors = makemkv::error_messages(&msg_lines);
    errors.truncate(50);
    // index.json: playlist number (or 100000 + stream number for a bare stream file) -> decrypted file
    let mut index = serde_json::Map::new();
    for t in makemkv::titles(&info) {
        if let (Some(n), Some(f)) = (t.playlist.as_deref().and_then(makemkv::playlist_number), &t.makemkv_file)
            && titles.join(f).is_file()
        {
            index.insert(n.to_string(), json!(f));
        }
    }
    write_json(&titles.join("index.json"), &index)?;
    let files: Vec<PathBuf> = fs::read_dir(&titles)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "mkv"))
        .collect();
    Ok(Decrypt {
        exit: runs.iter().map(|(c, _)| *c).max().unwrap_or(0),
        seconds: t0.elapsed().as_secs(),
        titles: files.len(),
        bytes: files.iter().filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum(),
        errors,
        failed_titles: makemkv::failed_titles(&msg_lines),
        write_errors: makemkv::write_errors(&msg_lines).into_iter().take(20).collect(),
        bad_spots: makemkv::bad_spots(&msg_lines).into_iter().map(|(file, offset)| Spot { file, offset }).collect(),
        reread: None,
    })
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Reread {
    pub spots: usize,
    pub ranges: usize,
    pub sectors_fixed: u64,
    pub sectors_unstable: u64,
}

/// Sector ranges [a, b) to re-read around each spot's sector, merged where they touch.
pub fn repair_ranges(lbas: &BTreeSet<u64>, before: u64, after: u64) -> Vec<(u64, u64)> {
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for &lba in lbas {
        let (a, b) = (lba.saturating_sub(before), lba + after);
        match ranges.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => ranges.push((a, b)),
        }
    }
    ranges
}

/// Drop the page cache for a byte range of the device, so the next read goes to the drive.
fn drop_cache(f: &File, off: u64, len: u64) {
    // SAFETY: an advisory call on an open descriptor.
    unsafe { libc::posix_fadvise(f.as_raw_fd(), off as libc::off_t, len as libc::off_t, libc::POSIX_FADV_DONTNEED) };
}

/// Read the sectors around each bad spot again from the drive and write them into disc.iso where two reads agree
/// with each other but not with the image. A drive sometimes returns wrong data without an error (seen on Mad
/// Men S2 D2: three spots, each read back the same three times later, all different from the first pass).
pub fn reread(dev: &str, out: &Path, spots: &[Spot], log: &mut File) -> anyhow::Result<Reread> {
    let c = &config::get().capture;
    let iso_path = out.join("disc.iso");
    let lbas: BTreeSet<u64> = {
        let img = udf::Image::open(&iso_path)?;
        spots.iter().map(|s| img.lba(&format!("/BDMV/STREAM/{}", s.file), s.offset).map(u64::from)).collect::<anyhow::Result<_>>()?
    };
    let ranges = repair_ranges(&lbas, c.repair_before, c.repair_after);
    let (mut fixed, mut unstable) = (0u64, 0u64);
    let drive = File::open(dev).with_context(|| dev.to_string())?;
    let iso = OpenOptions::new().read(true).write(true).open(&iso_path)?;
    for &(a, b) in &ranges {
        let mut c0 = a;
        while c0 < b {
            let n = REPAIR_CHUNK.min(b - c0);
            let (off, len) = (c0 * SECTOR, (n * SECTOR) as usize);
            c0 += n;
            let read = || -> Option<Vec<u8>> {
                drop_cache(&drive, off, len as u64);
                let mut buf = vec![0u8; len];
                drive.read_exact_at(&mut buf, off).ok().map(|_| buf)
            };
            let (Some(r1), Some(r2)) = (read(), read()) else {
                unstable += n;
                continue;
            };
            if r1 != r2 {
                unstable += n;
                continue;
            }
            let mut old = vec![0u8; len];
            iso.read_exact_at(&mut old, off)?;
            if old != r1 {
                fixed += old.chunks(SECTOR as usize).zip(r1.chunks(SECTOR as usize)).filter(|(x, y)| x != y).count() as u64;
                iso.write_all_at(&r1, off)?;
            }
        }
    }
    iso.sync_data()?;
    let res = Reread { spots: spots.len(), ranges: ranges.len(), sectors_fixed: fixed, sectors_unstable: unstable };
    log_line(log, &format!("re-read: {}", serde_json::to_string(&res)?));
    Ok(res)
}

/// Decrypt the image offline (which checks it against the disc's content hash table); while the disc is in the
/// drive (`dev`), re-read what failed, re-unpack only the stream files re-read and re-make only the titles that
/// failed or play those files, until it is clean, a round finds the same spots, a re-read changes nothing, or
/// `repair_rounds` is reached. MakeMKV gives up on a title after a few dozen hash failures, so a long damaged
/// stretch comes to light a piece per round.
pub fn verify_and_repair(dev: Option<&str>, out: &Path, log: &mut File) -> anyhow::Result<Value> {
    let max_rounds = config::get().capture.repair_rounds as usize;
    let work = work_dir(out);
    let mut rounds: Vec<Decrypt> = Vec::new();
    let r = (|| -> anyhow::Result<()> {
        // titles/ is made again: its old files do not count against the space
        fs::remove_dir_all(out.join("titles")).ok();
        let disc = disc_bytes(out);
        check_space(&[(&work, disc, "the unpacked disc"), (&out.join("titles"), disc, "titles (about the disc)")])?;
        unpack(out, &work, None)?;
        let mut b = decrypt_offline(out, Some(log), Some(&work), None)?;
        let mut prev: Option<BTreeSet<Spot>> = None;
        while let Some(dev) = dev {
            // a full disk is not the disc's fault: re-reading cannot help
            if b.bad_spots.is_empty() || !b.write_errors.is_empty() || rounds.len() + 1 > max_rounds {
                break;
            }
            let spots: BTreeSet<Spot> = b.bad_spots.iter().cloned().collect();
            if prev.as_ref() == Some(&spots) {
                break;
            }
            prev = Some(spots.clone());
            let r = reread(dev, out, &b.bad_spots, log)?;
            let fixed = r.sectors_fixed;
            b.reread = Some(r);
            if fixed == 0 {
                break;
            }
            let files: BTreeSet<String> = spots.iter().map(|s| s.file.clone()).collect();
            let paths: Vec<String> = files.iter().map(|f| format!("/BDMV/STREAM/{f}")).collect();
            unpack(out, &work, Some(&paths))?;
            let info = fs::read_to_string(out.join("makemkv_info.txt"))?;
            let streams = makemkv::title_streams(&info);
            let mut redo: BTreeSet<u32> = b.failed_titles.iter().copied().collect();
            redo.extend(streams.iter().filter(|(_, s)| s.iter().any(|f| files.contains(f))).map(|(i, _)| *i));
            let by_index = makemkv::titles(&info);
            for t in by_index.iter().filter(|t| redo.contains(&t.makemkv_index)) {
                if let Some(f) = &t.makemkv_file {
                    fs::remove_file(out.join("titles").join(f)).ok();
                }
            }
            let redo: Vec<u32> = redo.into_iter().collect();
            let next = decrypt_offline(out, Some(log), Some(&work), Some(&redo))?;
            rounds.push(std::mem::replace(&mut b, next));
        }
        rounds.push(b);
        Ok(())
    })();
    fs::remove_dir_all(&work).ok();
    r?;
    let repairs: Vec<&Reread> = rounds.iter().filter_map(|x| x.reread.as_ref()).collect();
    let mut v = serde_json::to_value(rounds.last().unwrap())?;
    let o = v.as_object_mut().unwrap();
    o.insert("rounds".into(), json!(rounds.len()));
    o.insert("repairs".into(), serde_json::to_value(repairs)?);
    Ok(v)
}

// ---------------------------------------------------------------- one capture

/// A capture that stopped before it made its image folder (drive not ready, size unreadable, too little space,
/// folder not creatable): nothing was read or written, so trying again later is safe (watch retries these).
#[derive(Debug)]
pub struct NotStarted(pub String);

impl std::fmt::Display for NotStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotStarted {}

fn not_started(msg: impl Into<String>) -> anyhow::Error {
    NotStarted(msg.into()).into()
}

/// An exclusive hold on a capture folder while a capture writes it (flock on its .capture.lock), so another
/// drive does not resume it meanwhile. Released when dropped or when the process ends.
pub struct FolderLock(#[allow(dead_code)] util::FileLock);

/// The folder's lock, None when another capture holds it.
pub fn lock_folder(out: &Path) -> anyhow::Result<Option<FolderLock>> {
    Ok(util::FileLock::take(&out.join(".capture.lock"))?.map(FolderLock))
}

/// Whether disc.json (an image folder's) is of the disc `info` describes: the same label, size and UUID (a
/// disc without a UUID is never matched).
pub fn same_disc(disc_json: &Value, info: &drive::DiscInfo) -> bool {
    let uuid = info.uuid.as_deref().filter(|u| !u.is_empty());
    uuid.is_some()
        && disc_json["ID_FS_UUID"].as_str() == uuid
        && disc_json["bytes"].as_u64().is_some()
        && disc_json["bytes"].as_u64() == info.bytes
        && disc_json["ID_FS_LABEL"].as_str() == Some(info.label.as_str())
}

/// The bytes an image folder's capture read, if it can be continued: disc.iso and a readable disc.map, and
/// either sectors left unread or no summary.json (the capture was cut off).
fn unfinished(dir: &Path) -> Option<u64> {
    if !dir.join("disc.iso").is_file() {
        return None;
    }
    let m = ddrescue::map_stats(&dir.join("disc.map")).ok()?;
    (m.unread_bytes > 0 || !dir.join("summary.json").exists()).then_some(m.rescued_bytes)
}

/// Image folders of this disc that can be continued, the one that read most first (then the newest).
pub fn resume_candidates(images: &Path, info: &drive::DiscInfo) -> Vec<PathBuf> {
    let mut found: Vec<(u64, String, PathBuf)> = fs::read_dir(images)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|d| read_json(&d.join("disc.json")).is_ok_and(|j| same_disc(&j, info)))
        .filter_map(|d| {
            let rescued = unfinished(&d)?;
            Some((rescued, d.file_name()?.to_string_lossy().into_owned(), d))
        })
        .collect();
    found.sort_by(|a, b| (b.0, &b.1).cmp(&(a.0, &a.1)));
    found.into_iter().map(|x| x.2).collect()
}

/// The earlier capture of this disc a new capture continues (capture.resume), locked; None: start a new one.
pub fn resumable(info: &drive::DiscInfo) -> Option<(PathBuf, FolderLock)> {
    let cfg = config::get();
    if !cfg.capture.resume {
        return None;
    }
    resume_candidates(&cfg.paths.images, info).into_iter().find_map(|d| Some((d.clone(), lock_folder(&d).ok()??)))
}

/// summary.json after another run: the earlier summary (`prior`, if any) with `run` appended, `last` and `disc`
/// brought up to date; else a new one.
fn summary_with(prior: Option<Value>, info: &drive::DiscInfo, started: &str, run: Value, last: Value) -> Value {
    match prior.filter(|p| p["runs"].is_array()) {
        Some(mut s) => {
            s["runs"].as_array_mut().unwrap().push(run);
            s["last"] = last;
            s["disc"] = json!(info);
            s
        }
        None => json!({"label": info.label, "kind": info.kind, "started": started, "disc": info, "runs": [run], "last": last}),
    }
}

/// Capture the disc in `dev` into a new image folder, or (capture.resume) continue the earlier capture of the same
/// disc that left sectors unread, in whichever drive it was made: ddrescue carries on with that folder's map (a map
/// is a drive-independent record of what is read), and summary.json gets another run (`resumed`: what the folder
/// held before). Returns the folder.
pub fn capture(dev: &str, retry_minutes: Option<u64>) -> anyhow::Result<PathBuf> {
    let cfg = config::get();
    let images = &cfg.paths.images;
    let st = drive::status(dev);
    if st != "disc_ok" {
        return Err(not_started(format!("{dev}: {st}")));
    }
    let info = drive::disc_info(dev);
    if info.kind == Kind::None {
        return Err(not_started(format!("{dev}: cannot read the disc's size")));
    }
    let free = free_bytes(images).map_err(|e| not_started(format!("{e:#}")))?;
    let need = min_free(info.kind);
    if free < need {
        return Err(not_started(format!(
            "only {} GB free in {}; a {} needs {} GB",
            free / GIB,
            images.display(),
            info.kind.as_str(),
            need / GIB
        )));
    }
    let started = util::now();
    let mut run_info = serde_json::Map::new();
    run_info.insert("started".into(), json!(started));
    run_info.insert("device".into(), json!(dev));
    run_info.insert("drive".into(), json!(drive::model(dev)));
    // The same disc again (either drive) after a capture that left sectors unread: continue that one.
    let (out, _lock, prior) = match resumable(&info) {
        Some((out, lock)) => {
            let before = ddrescue::map_stats(&out.join("disc.map"))?;
            run_info.insert("resumed".into(), json!({"rescued_bytes": before.rescued_bytes, "unread_bytes": before.unread_bytes}));
            let prior = read_json(&out.join("summary.json")).ok();
            (out, lock, prior)
        }
        None => {
            let out = images.join(format!("{}-{}", safe(&info.label), chrono::Utc::now().format("%Y%m%d-%H%M")));
            fs::create_dir_all(images).map_err(|e| not_started(format!("{}: {e}", images.display())))?;
            fs::create_dir(&out).map_err(|e| not_started(format!("{}: {e}", out.display())))?;
            let lock = lock_folder(&out)?.ok_or_else(|| anyhow!("{}: another capture holds it", out.display()))?;
            write_json(
                &out.join("disc.json"),
                &json!({"ID_FS_LABEL": info.label, "ID_FS_UUID": info.uuid, "ID_FS_TYPE": info.fs, "bytes": info.bytes, "started": started}),
            )?;
            (out, lock, None)
        }
    };
    let started = prior.as_ref().and_then(|p| p["started"].as_str().map(String::from)).unwrap_or(started);
    let retry = retry_minutes.unwrap_or(cfg.capture.retry_minutes);
    let mut log = OpenOptions::new().create(true).append(true).open(out.join("capture.log"))?;
    if let Some(r) = run_info.get("resumed") {
        log_line(&mut log, &format!("resuming this capture from {dev} ({}): {r}", drive::model(dev)));
    }
    let res = match info.kind {
        Kind::Dvd => capture_dvd(dev, &out, &info.label, &mut log, retry)?,
        _ => capture_bluray(dev, &out, &mut log, retry)?,
    };
    run_info.extend(res);
    run_info.insert("finished".into(), json!(util::now()));
    let last = last_totals(&run_info["map"]);
    let mut summary = summary_with(prior, &info, &started, Value::Object(run_info), last);
    let this_run = summary["runs"].as_array().and_then(|r| r.last()).cloned().unwrap_or(Value::Null);
    let reason = if info.kind == Kind::Bluray {
        let reason = unverified(&this_run["backup"]);
        mark_verified(&mut summary, reason.as_deref());
        reason
    } else {
        mark_navs(&mut summary, this_run.get("nav_check"))
    };
    write_json(&out.join("summary.json"), &summary)?;
    if let Some(r) = reason {
        bail!("capture {} is not verified: {r}", out.display());
    }
    Ok(out)
}

/// Put a Blu-ray decrypt result into summary.json (runs[-1].backup, last.errors) and write pass1.json.
fn record_titles(out: &Path, b: &Value) -> anyhow::Result<()> {
    let sf = out.join("summary.json");
    let mut s = read_json(&sf)?;
    if let Some(run) = s["runs"].as_array_mut().and_then(|r| r.last_mut()) {
        run["backup"] = b.clone();
    }
    if !s["last"].is_object() {
        s["last"] = json!({});
    }
    let last = s["last"].as_object_mut().unwrap();
    last.remove("errors");
    let errors: Vec<Value> = b["errors"].as_array().cloned().unwrap_or_default();
    let exit = b["exit"].as_i64().unwrap_or(0);
    if !errors.is_empty() || exit != 0 {
        let e = if errors.is_empty() { vec![json!(format!("makemkvcon exit {exit}"))] } else { errors.into_iter().take(5).collect() };
        last.insert("errors".into(), Value::Array(e));
    }
    let ok = !last.contains_key("errors");
    let reason = unverified(b);
    mark_verified(&mut s, reason.as_deref());
    write_json(&sf, &s)?;
    write_json(&out.join("pass1.json"), &json!({"label": s["label"], "kind": "bluray", "finished": util::now(), "titles_ok": ok && reason.is_none()}))
}

/// summary.json `verified` (Blu-ray: the offline decrypt ran to the end, see unverified; DVD: see mark_navs), with `unverified` the
/// reason when false, also put first in last.errors (where disc_titles shows it and retention sees it).
fn mark_verified(s: &mut Value, reason: Option<&str>) {
    let o = s.as_object_mut().expect("summary is an object");
    o.insert("verified".into(), json!(reason.is_none()));
    o.remove("unverified");
    if let Some(r) = reason {
        o.insert("unverified".into(), json!(r));
        if !o.get("last").is_some_and(Value::is_object) {
            o.insert("last".into(), json!({}));
        }
        let last = o["last"].as_object_mut().unwrap();
        let mut e = vec![json!(r)];
        e.extend(last.get("errors").and_then(Value::as_array).into_iter().flatten().filter(|x| x.as_str() != Some(r)).take(4).cloned());
        last.insert("errors".into(), Value::Array(e));
    }
}

/// The part of a capture that needs no disc (Blu-ray: decrypt into titles/, re-reading bad spots from `dev` if given).
/// If verify_and_repair did not already make titles/ while the disc was in (or with `dev`, to re-read again, e.g.
/// after cleaning the disc), decrypt disc.iso into titles/. Then pass1.json (the identifier can start). Errors land
/// in summary.json (last.errors), where disc_titles shows them. A DVD gets its NAV pack check (finish_dvd; None when
/// capture.nav_check is off). A Blu-ray capture that is not
/// verified (a decrypt that failed or could not write its titles) is decrypted again; if it still is not, the
/// reason goes into summary.json (`verified` false) and finish fails.
pub fn finish(out: &Path, dev: Option<&str>) -> anyhow::Result<Option<serde_json::Value>> {
    let summary = read_json(&out.join("summary.json"))?;
    if summary["kind"] != "bluray" {
        return finish_dvd(out, dev, summary);
    }
    let mut b = summary["runs"].as_array().and_then(|r| r.last()).map(|r| r["backup"].clone()).unwrap_or(Value::Null);
    if b.is_null() || dev.is_some() || !out.join("titles/index.json").exists() || unverified(&b).is_some() {
        let mut log = OpenOptions::new().create(true).append(true).open(out.join("capture.log"))?;
        b = verify_and_repair(dev, out, &mut log).unwrap_or_else(|e| {
            log_line(&mut log, &format!("decrypt failed: {e:#}"));
            json!({"error": format!("{e:#}")})
        });
    }
    record_titles(out, &b)?;
    if let Some(r) = unverified(&b) {
        bail!("capture {} is not verified: {r}", out.display());
    }
    Ok(Some(b))
}

/// `capture DEVICE [--retry-minutes N]`: prints the folder, then runs finish.
pub fn cli_capture(args: &[String]) -> anyhow::Result<()> {
    let (mut dev, mut retry) = (None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--retry-minutes" => retry = Some(it.next().ok_or_else(|| anyhow!("--retry-minutes needs N"))?.parse()?),
            _ if dev.is_none() && !a.starts_with("--") => dev = Some(a.clone()),
            _ => bail!("usage: capture DEVICE [--retry-minutes N]"),
        }
    }
    let dev = dev.ok_or_else(|| anyhow!("usage: capture DEVICE [--retry-minutes N]"))?;
    let out = capture(&dev, retry)?;
    println!("{}", out.display());
    // capture() already verified the image (with re-reads) while the disc was in the drive.
    finish(&out, None)?;
    // Eject like `watch` does (capture.eject), so the drive is free for the next disc while the image waits
    // to be identified and ripped.
    if config::get().capture.eject {
        drive::eject(&dev);
    }
    Ok(())
}

/// `finish FOLDER [--device DEV]`: prints the decrypt result (DVD: the NAV pack check).
pub fn cli_finish(args: &[String]) -> anyhow::Result<()> {
    let (mut folder, mut dev) = (None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--device" => dev = Some(it.next().ok_or_else(|| anyhow!("--device needs DEV"))?.clone()),
            _ if folder.is_none() && !a.starts_with("--") => folder = Some(PathBuf::from(a)),
            _ => bail!("usage: finish FOLDER [--device DEV]"),
        }
    }
    let folder = folder.ok_or_else(|| anyhow!("usage: finish FOLDER [--device DEV]"))?;
    let r = finish(&folder, dev.as_deref())?;
    let mut so = std::io::stdout().lock();
    let mut ser = serde_json::Serializer::with_formatter(&mut so, serde_json::ser::PrettyFormatter::with_indent(b" "));
    serde::Serialize::serialize(&r, &mut ser)?;
    writeln!(so)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_names() {
        assert_eq!(safe("MAD MEN: SEASON 2"), "MAD_MEN_SEASON_2");
        assert_eq!(safe("  "), "nolabel");
        assert_eq!(safe("Holiday, The"), "Holiday_The");
        assert_eq!(safe("a.b-c_d"), "a.b-c_d");
    }

    fn disc(label: &str, uuid: Option<&str>, bytes: u64) -> drive::DiscInfo {
        drive::DiscInfo { label: label.into(), uuid: uuid.map(String::from), fs: Some("udf".into()), bytes: Some(bytes), kind: Kind::Dvd }
    }

    const PARTIAL_MAP: &str = "# Mapfile\n0x10000000 ? 1\n0x00000000 0x10000000 +\n0x10000000 0x10000000 ?\n";
    const FULL_MAP: &str = "# Mapfile\n0x20000000 + 2\n0x00000000 0x20000000 +\n";

    /// An image folder as a capture leaves it: disc.json, disc.iso, disc.map, and summary.json when `summary`.
    fn folder(images: &Path, name: &str, uuid: &str, bytes: u64, map: &str, summary: bool) -> PathBuf {
        let d = images.join(name);
        fs::create_dir(&d).unwrap();
        write_json(&d.join("disc.json"), &json!({"ID_FS_LABEL": "LOGICAL\\ VOLUME\\ IDENTIFIER", "ID_FS_UUID": uuid, "bytes": bytes})).unwrap();
        fs::write(d.join("disc.iso"), b"").unwrap();
        fs::write(d.join("disc.map"), map).unwrap();
        if summary {
            write_json(&d.join("summary.json"), &json!({"label": "x", "kind": "dvd", "started": "2026-12-20T17:51:33+00:00", "runs": [{"device": "/dev/sr1"}], "last": {}})).unwrap();
        }
        d
    }

    #[test]
    fn same_disc_needs_label_uuid_and_size() {
        let j = json!({"ID_FS_LABEL": "A", "ID_FS_UUID": "38725e7a00000000", "bytes": 4_335_828_992u64});
        assert!(same_disc(&j, &disc("A", Some("38725e7a00000000"), 4_335_828_992)));
        assert!(!same_disc(&j, &disc("B", Some("38725e7a00000000"), 4_335_828_992)));
        assert!(!same_disc(&j, &disc("A", Some("38725e7a00000001"), 4_335_828_992)));
        assert!(!same_disc(&j, &disc("A", Some("38725e7a00000000"), 4_335_828_993)));
        // no UUID: never matched
        let none = json!({"ID_FS_LABEL": "A", "ID_FS_UUID": null, "bytes": 1});
        assert!(!same_disc(&none, &disc("A", None, 1)));
        assert!(!same_disc(&json!({"ID_FS_LABEL": "A", "ID_FS_UUID": "", "bytes": 1}), &disc("A", Some(""), 1)));
    }

    #[test]
    fn resume_picks_an_unfinished_capture_of_this_disc() {
        let t = tempfile::tempdir().unwrap();
        let images = t.path();
        let label = "LOGICAL\\ VOLUME\\ IDENTIFIER";
        let info = disc(label, Some("38725e7a00000000"), 4_335_828_992);
        // a finished capture of the disc, one of another disc, one without its image: none can be continued
        folder(images, "A-20261219-1000", "38725e7a00000000", 4_335_828_992, FULL_MAP, true);
        folder(images, "B-20261220-1000", "38725e7a00000001", 4_335_828_992, PARTIAL_MAP, true);
        let gone = folder(images, "C-20261220-1100", "38725e7a00000000", 4_335_828_992, PARTIAL_MAP, true);
        fs::remove_file(gone.join("disc.iso")).unwrap();
        assert!(resume_candidates(images, &info).is_empty());
        // the partial one (pass 1 stopped for diminishing returns) and one cut off before its summary
        let partial = folder(images, "LOGICAL_VOLUME_IDENTIFIER-20261220-1751", "38725e7a00000000", 4_335_828_992, PARTIAL_MAP, true);
        let cut = folder(images, "LOGICAL_VOLUME_IDENTIFIER-20261220-2300", "38725e7a00000000", 4_335_828_992, FULL_MAP, false);
        // the one that read more first
        assert_eq!(resume_candidates(images, &info), vec![cut.clone(), partial.clone()]);
        // a capture holding the folder's lock keeps it from being resumed
        let held = lock_folder(&cut).unwrap().unwrap();
        assert!(lock_folder(&cut).unwrap().is_none());
        drop(held);
        assert!(lock_folder(&cut).unwrap().is_some());
    }

    #[test]
    fn resumed_run_is_appended() {
        let info = disc("X", Some("u"), 10);
        let prior = json!({"label": "X", "kind": "dvd", "started": "2026-12-20T17:51:33+00:00", "disc": {},
                           "runs": [{"device": "/dev/sr1", "pass1": {"exit": "diminishing"}}], "last": {"unread_bytes": 5, "errors": ["e"]}});
        let s = summary_with(Some(prior), &info, "2026-12-21T09:00:00+00:00", json!({"device": "/dev/sr0", "resumed": {"rescued_bytes": 5}}), json!({"unread_bytes": 0}));
        assert_eq!(s["runs"].as_array().unwrap().len(), 2);
        assert_eq!(s["runs"][0]["device"], "/dev/sr1");
        assert_eq!(s["runs"][1]["device"], "/dev/sr0");
        assert_eq!(s["started"], "2026-12-20T17:51:33+00:00");
        assert_eq!(s["last"], json!({"unread_bytes": 0}));
        assert_eq!(s["disc"]["uuid"], "u");
        // no earlier summary (the capture was cut off): a new one with this run
        let n = summary_with(None, &info, "t", json!({"device": "/dev/sr0"}), json!({}));
        assert_eq!(n["runs"].as_array().unwrap().len(), 1);
        assert_eq!(n["started"], "t");
        assert_eq!(n["kind"], "dvd");
    }

    #[test]
    fn ranges() {
        let l: BTreeSet<u64> = [100, 500, 5000].into_iter().collect();
        assert_eq!(repair_ranges(&l, 128, 1024), vec![(0, 1524), (4872, 6024)]);
        assert!(repair_ranges(&BTreeSet::new(), 1, 1).is_empty());
    }

    #[test]
    fn record_titles_shapes() {
        let d = tempfile::tempdir().unwrap();
        write_json(&d.path().join("summary.json"), &json!({"label": "X", "kind": "bluray", "runs": [{"map": {}}], "last": {"rescued_bytes": 1, "errors": ["old"]}})).unwrap();
        record_titles(d.path(), &json!({"exit": 0, "errors": []})).unwrap();
        let s = read_json(&d.path().join("summary.json")).unwrap();
        assert!(s["last"].get("errors").is_none());
        assert_eq!(s["runs"][0]["backup"]["exit"], 0);
        assert_eq!(read_json(&d.path().join("pass1.json")).unwrap()["titles_ok"], true);
        record_titles(d.path(), &json!({"exit": 1, "errors": []})).unwrap();
        let s = read_json(&d.path().join("summary.json")).unwrap();
        assert_eq!(s["last"]["errors"][0], "makemkvcon exit 1");
        assert_eq!(read_json(&d.path().join("pass1.json")).unwrap()["titles_ok"], false);
        assert_eq!(s["verified"], true); // hash failures are the disc's, not a failed verify
    }

    /// The decrypt result of the Mad Men S2 D3 capture whose disk filled up (2026-12-19): exit 0, 25 titles saved,
    /// 14 failed with "No space left on device" or "Internal error ... (178)".
    fn full_disk_backup() -> Value {
        let msgs = include_str!("../tests/fixtures/bd_decrypt_enospc.txt");
        json!({
            "exit": 0, "titles": 25, "errors": makemkv::error_messages(msgs), "failed_titles": makemkv::failed_titles(msgs),
            "write_errors": makemkv::write_errors(msgs), "bad_spots": [], "rounds": 1, "repairs": [],
        })
    }

    #[test]
    fn full_disk_is_unverified() {
        let b = full_disk_backup();
        let r = unverified(&b).unwrap();
        assert!(r.starts_with("MakeMKV could not write 14 title(s) (14 write errors"), "{r}");
        assert!(unverified(&json!({"exit": 0, "errors": [], "write_errors": [], "failed_titles": []})).is_none());
        assert!(unverified(&json!({"exit": 0, "errors": []})).is_none()); // captures from before write_errors
        // ... whose errors hold the write failures (the real Mad Men S2 D3 summary.json)
        let mut old = b.clone();
        old.as_object_mut().unwrap().remove("write_errors");
        let ro = unverified(&old).unwrap();
        assert!(ro.starts_with("MakeMKV could not write 14 title(s) ("), "{ro}"); // errors holds 50 at most, of either kind
        let hash = json!({"exit": 0, "failed_titles": [1], "errors": ["Failed to save title 1 to file x", "Encountered 12 errors of type 'HashCheck Error'"]});
        assert!(unverified(&hash).is_none());
        assert!(unverified(&json!({"error": "not enough space"})).unwrap().contains("not enough space"));

        let d = tempfile::tempdir().unwrap();
        write_json(&d.path().join("summary.json"), &json!({"label": "X", "kind": "bluray", "runs": [{"map": {}}], "last": {"unread_bytes": 0}})).unwrap();
        record_titles(d.path(), &b).unwrap();
        let s = read_json(&d.path().join("summary.json")).unwrap();
        assert_eq!(s["verified"], false);
        assert_eq!(s["unverified"].as_str().unwrap(), r);
        assert_eq!(s["last"]["errors"][0].as_str().unwrap(), r);
        assert_eq!(s["last"]["errors"].as_array().unwrap().len(), 5);
        assert_eq!(read_json(&d.path().join("pass1.json")).unwrap()["titles_ok"], false);
        // a later clean decrypt clears it
        record_titles(d.path(), &json!({"exit": 0, "errors": [], "write_errors": []})).unwrap();
        let s = read_json(&d.path().join("summary.json")).unwrap();
        assert_eq!(s["verified"], true);
        assert!(s.get("unverified").is_none() && s["last"].get("errors").is_none());
    }

    fn nav(lbn: u32) -> Vec<u8> {
        let mut s = vec![0u8; SECTOR as usize];
        s[14..18].copy_from_slice(&[0, 0, 1, 0xBB]);
        s[0x26..0x2A].copy_from_slice(&[0, 0, 1, 0xBF]);
        s[0x2D..0x31].copy_from_slice(&lbn.to_be_bytes());
        s
    }

    /// `finish` on a DVD image with a NAV pack from elsewhere: marked unread in the map, not verified, and so a
    /// capture the disc inserted again continues; once the sectors are right it is verified.
    #[test]
    fn finish_checks_a_dvd() {
        let t = tempfile::tempdir().unwrap();
        let out = folder(t.path(), "X-20261222-0454", "38725e7a00000000", 409_600, "# Mapfile\n0x0 + 1\n0x0 0x64000 +\n", true);
        let mut img = vec![0u8; 200 * SECTOR as usize];
        for (at, lbn) in [(10usize, 0u32), (50, 40), (90, 7), (130, 120), (170, 160)] {
            img[at * 2048..(at + 1) * 2048].copy_from_slice(&nav(lbn));
        }
        fs::write(out.join("disc.iso"), &img).unwrap();
        let label = "LOGICAL\\ VOLUME\\ IDENTIFIER";
        let info = disc(label, Some("38725e7a00000000"), 409_600);
        assert!(resume_candidates(t.path(), &info).is_empty());
        let e = finish(&out, None).unwrap_err().to_string();
        assert!(e.contains("1 of 5 NAV packs carry another place's address, disc sectors 51-129 are marked unread"), "{e}");
        let s = read_json(&out.join("summary.json")).unwrap();
        assert_eq!(s["verified"], false);
        assert_eq!(s["last"]["unread_bytes"], 79 * 2048);
        assert_eq!(s["last"]["errors"], json!([s["unverified"]]));
        assert_eq!(s["runs"][0]["nav_check"]["misplaced"], json!([{"first_sector": 51, "last_sector": 129, "nav_packs": 1}]));
        let m = ddrescue::map_stats(&out.join("disc.map")).unwrap();
        assert_eq!((m.by_status.untried, m.bad_areas), (79 * 2048, 1));
        assert_eq!(resume_candidates(t.path(), &info), vec![out.clone()]);
        // read right, as another drive's re-read leaves it
        img[90 * 2048..91 * 2048].copy_from_slice(&nav(80));
        fs::write(out.join("disc.iso"), &img).unwrap();
        fs::write(out.join("disc.map"), "# Mapfile\n0x0 + 1\n0x0 0x64000 +\n").unwrap();
        assert_eq!(finish(&out, None).unwrap().unwrap()["misplaced"], json!([]));
        let s = read_json(&out.join("summary.json")).unwrap();
        assert_eq!((&s["verified"], &s["last"]["unread_bytes"]), (&json!(true), &json!(0)));
        assert!(s.get("unverified").is_none() && s["last"].get("errors").is_none());
        assert!(resume_candidates(t.path(), &info).is_empty());
    }

    #[test]
    fn nav_check_results() {
        assert!(nav_unverified(&json!({"error": "x"})).unwrap().contains("check failed: x"));
        assert!(nav_unverified(&json!({"misplaced": [], "nav_packs": 0})).is_none());
        // sectors the drive could not read, nothing misplaced: neither verified nor refused, as before the check
        let mut s = json!({"last": {"unread_bytes": 2048}, "verified": true});
        assert!(mark_navs(&mut s, Some(&json!({"misplaced": []}))).is_none());
        assert!(s.get("verified").is_none());
        // the check switched off clears its refusal, and no other error
        let mut s = json!({"last": {"unread_bytes": 0, "errors": ["r", "other"]}, "verified": false, "unverified": "r"});
        assert!(mark_navs(&mut s, None).is_none());
        assert_eq!(s, json!({"last": {"unread_bytes": 0, "errors": ["other"]}}));
    }

    #[test]
    fn finish_fails_unverified() {
        // finish decrypts an unverified capture again; with no disc.iso to unpack that fails too, so finish
        // records the failure and returns an error (the CLI exits 1)
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("X-20261219-0317");
        fs::create_dir(&out).unwrap();
        fs::create_dir(out.join("titles")).unwrap();
        fs::write(out.join("titles/index.json"), "{}").unwrap();
        write_json(&out.join("summary.json"), &json!({"label": "X", "kind": "bluray", "runs": [{"map": {}, "backup": full_disk_backup()}], "last": {"unread_bytes": 0}})).unwrap();
        let e = finish(&out, None).unwrap_err().to_string();
        assert!(e.contains("is not verified: the decrypt failed"), "{e}");
        let s = read_json(&out.join("summary.json")).unwrap();
        assert_eq!(s["verified"], false);
        assert!(s["runs"][0]["backup"]["error"].is_string());
        assert!(cli_finish(&[out.display().to_string()]).is_err());
        assert!(!out.join(".unpack").exists());
    }

    #[test]
    fn space_adds_up_per_filesystem() {
        let (a, b) = (Path::new("/img"), Path::new("/scratch"));
        // one disk, 100 GB free: a 49 GB disc unpacked + 49 GB of titles + 2 GiB margin does not fit
        let one = |_: &Path| Ok((1, 100_000_000_000));
        let r = space_shortfall(&[(a, 49_000_000_000, "the unpacked disc"), (a, 49_000_000_000, "titles")], one).unwrap().unwrap();
        assert!(r.contains("/img has 100.0 GB free, needs 100.1 GB (the unpacked disc 49.0 GB + titles 49.0 GB + 2 GB margin)"), "{r}");
        assert!(space_shortfall(&[(a, 40_000_000_000, "x"), (a, 40_000_000_000, "y")], one).unwrap().is_none());
        // unpacking on another disk: each needs only its own share
        let two = |p: &Path| Ok(if p == b { (2, 60_000_000_000) } else { (1, 60_000_000_000) });
        assert!(space_shortfall(&[(b, 49_000_000_000, "the unpacked disc"), (a, 49_000_000_000, "titles")], two).unwrap().is_none());
        assert!(space_shortfall(&[(a, 59_000_000_000, "titles")], two).unwrap().is_some());
    }

    #[test]
    fn title_sizes() {
        let info = include_str!("../tests/fixtures/bd_makemkv_info.txt");
        let all = titles_bytes(info, None);
        assert!(all > titles_bytes(info, Some(&[0])) && titles_bytes(info, Some(&[0])) == 10_326_484_992);
        assert_eq!(titles_bytes(info, Some(&[])), 0);
    }
}
