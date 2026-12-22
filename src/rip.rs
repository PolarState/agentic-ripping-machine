//! Rip a disc image with MakeMKV into staging; writes rip.json. (owner: capture worker)
//!
//! Every title of at least MIN_TITLE_S, from the image, never from the drive. DVD images are read as
//! iso:<disc.iso> (MakeMKV handles CSS itself). A Blu-ray's titles were already written, decrypted, by the
//! capture (titles/): they are copied. An older capture's Blu-ray backup is read as file:<backup>.
//! rip.json lists, per ripped file, the title it came from (DVD title number or Blu-ray playlist number), so
//! filing can match files to the identifier's episode map. MakeMKV numbers a rip's titles among those at least
//! `rip.min_title_s` long, so the rip lists the image at that length first and finds each title's file by that
//! numbering (`rip_index`), not by disc_titles' (dr-8ug).
//!
//! Before anything is written the rip checks staging has room: the titles' sizes (MakeMKV's, or the decrypted
//! files' for a Blu-ray) plus `rip.min_free_gb` left over. Short of that it refuses with `NoSpace` (the pipeline
//! holds the disc as `staging_space`) instead of failing halfway with ENOSPC.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use regex::Regex;
use serde_json::{Value, json};

use crate::{capture, config, dvdcells, makemkv, ops, salvage, util};

/// Titles shorter than this are not ripped (`rip.min_title_s`).
pub fn min_title_s() -> u64 {
    crate::config::get().rip.min_title_s
}

fn length_s(t: &Value) -> u64 {
    t["length_s"].as_u64().unwrap_or(0)
}

/// A title's output file under `dir`, if MakeMKV named one and it exists and the title is long enough.
fn ripped_file(dir: &Path, t: &Value) -> Option<PathBuf> {
    let name = t["makemkv_file"].as_str().filter(|s| !s.is_empty())?;
    let f = dir.join(name);
    (f.is_file() && length_s(t) >= min_title_s()).then_some(f)
}

/// MakeMKV numbers the titles of a rip among those at least `--minlength` long, and names its files `_tNN` by
/// that number, so a title's index in disc_titles (listed at a lower minlength) is not its index in the rip:
/// Greenwood_Disc_01 lists A1_t00 (76 s) before the feature B1_t01, and the rip at 120 s writes the feature as
/// B1_t00. Each title is found in `rip` (MakeMKV's listing at the rip's minlength) by its DVD title or Blu-ray
/// playlist, then by length when that leaves more than one, then in order among titles alike in both; the result is (rip index, file name) per title,
/// None for a title too short to rip or not found exactly once.
fn rip_entries(titles: &[Value], rip: &[makemkv::Title]) -> Vec<Option<(u32, Option<String>)>> {
    let key = |t: &Value| (t["dvd_title"].as_u64(), t["playlist"].as_str().filter(|s| !s.is_empty()).map(String::from), length_s(t));
    let found: Vec<Option<&makemkv::Title>> = titles
        .iter()
        .enumerate()
        .map(|(i, t)| {
            if length_s(t) < min_title_s() {
                return None;
            }
            let dvd = t["dvd_title"].as_u64();
            let playlist = t["playlist"].as_str().filter(|s| !s.is_empty());
            let mut c: Vec<&makemkv::Title> = rip
                .iter()
                .filter(|r| match (dvd, playlist) {
                    (Some(n), _) if r.dvd_title.is_some() => r.dvd_title.map(u64::from) == Some(n),
                    (_, Some(p)) => r.playlist.as_deref() == Some(p),
                    _ => true,
                })
                .collect();
            if c.len() > 1 {
                c.retain(|r| r.length_s.abs_diff(length_s(t)) <= 1);
            }
            if c.len() > 1 {
                // Titles alike in all of that (a DVD's angles: one title number, one length) pair up in order.
                let same: Vec<usize> = (0..titles.len()).filter(|&j| key(&titles[j]) == key(t)).collect();
                if same.len() == c.len() {
                    return same.iter().position(|&j| j == i).map(|k| c[k]);
                }
            }
            (c.len() == 1).then(|| c[0])
        })
        .collect();
    // A rip title claimed by two disc titles belongs to neither.
    found
        .iter()
        .map(|f| {
            let r = (*f)?;
            let claims = found.iter().filter(|o| o.is_some_and(|o| o.makemkv_index == r.makemkv_index)).count();
            (claims == 1).then(|| (r.makemkv_index, r.makemkv_file.clone().filter(|s| !s.is_empty())))
        })
        .collect()
}

/// The file MakeMKV wrote under `dir` for rip index `index`: the name its listing gave, else the one file named
/// `*_tNN.mkv` (MakeMKV names files `<prefix>_tNN.mkv`, and the prefix can differ between listing and rip).
fn output_file(dir: &Path, index: u32, name: Option<&str>) -> Option<PathBuf> {
    if let Some(f) = name.map(|n| dir.join(n)).filter(|f| f.is_file()) {
        return Some(f);
    }
    let suffix = format!("_t{index:02}.mkv");
    let mut hits = fs::read_dir(dir).ok()?.flatten().map(|e| e.path())
        .filter(|p| p.is_file() && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(&suffix)));
    let f = hits.next()?;
    hits.next().is_none().then_some(f)
}

/// Whether an earlier rip.json is a complete rip that can be used again: MakeMKV exited 0, reported no
/// failures, saved at least one file, and every file it listed is still there with the same size and was matched
/// to its title by the rip's own numbering (`rip_index`; rips from before dr-8ug matched by disc_titles' index,
/// which can name the wrong file, and are ripped again) or was ripped by ffmpeg (`ripped_by`, see `ffmpeg_title`).
pub fn complete(res: &Value) -> bool {
    let files = res["files"].as_array().map(Vec::as_slice).unwrap_or_default();
    res["exit"].as_i64() == Some(0)
        && res["failed"].as_array().is_none_or(Vec::is_empty)
        && !files.is_empty()
        && files.iter().all(|f| {
            if f["rip_index"].as_u64().is_none() && f["ripped_by"] != "ffmpeg" {
                return false;
            }
            let len = f["file"].as_str().and_then(|p| fs::metadata(p).ok()).map(|m| m.len());
            len.is_some() && len == f["bytes"].as_u64()
        })
}

/// Clear what an earlier rip left in `out` (its .mkv files, rip.json, makemkv.log), so that the new rip's
/// files are the only ones there. Nothing else in the folder is touched.
fn clear_earlier(out: &Path) -> anyhow::Result<()> {
    for e in fs::read_dir(out)?.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if p.is_file() && (name.ends_with(".mkv") || name == "rip.json" || name == "makemkv.log") {
            fs::remove_file(&p).with_context(|| format!("{}", p.display()))?;
        }
    }
    Ok(())
}

/// The .mkv names MakeMKV says it saved (the last parameter of a MSG line).
fn saved_files(log: &str) -> BTreeSet<String> {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"MSG:\d+,\d+,\d+,"[^"]*","[^"]*","[^"]*","([^"]+\.mkv)""#).unwrap());
    RE.captures_iter(log).map(|c| c[1].to_string()).collect()
}

fn failures(log: &str) -> Vec<String> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"Failed to save title|uncorrectable|Error '").unwrap());
    log.lines()
        .filter(|l| l.starts_with("MSG:") && RE.is_match(l))
        .filter_map(makemkv::parse_msg)
        .map(|m| m.message.chars().take(300).collect())
        .collect()
}

const GIB: u64 = 1 << 30;

/// Listing the image before the rip: 2-17 s normally, an hour for a structure-protected disc (whose rip scans
/// it as long again).
const RIP_LISTING_S: u64 = 3 * 3600;

/// Staging has too little room for a rip: `need` bytes (the titles plus `rip.min_free_gb`), `free` available.
#[derive(Debug)]
pub struct NoSpace {
    pub need: u64,
    pub free: u64,
    pub dir: PathBuf,
}

impl std::fmt::Display for NoSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "needs {} GB in staging ({}), {} GB free",
            self.need.div_ceil(GIB),
            self.dir.display(),
            self.free / GIB
        )
    }
}

impl std::error::Error for NoSpace {}

/// "5.6 GB", "812.3 MB": MakeMKV's human size, in bytes.
fn human_bytes(s: &str) -> Option<u64> {
    let mut it = s.split_whitespace();
    let n: f64 = it.next()?.replace(',', ".").parse().ok()?;
    let unit: u64 = match it.next()?.to_ascii_uppercase().as_str() {
        "KB" => 1 << 10,
        "MB" => 1 << 20,
        "GB" => 1 << 30,
        "TB" => 1 << 40,
        _ => return None,
    };
    Some((n * unit as f64) as u64)
}

/// DVD-Video's highest mux rate, 10.08 Mbit/s, in bytes: what a title MakeMKV gave no size for can take at most.
const DVD_MAX_BYTES_PER_S: u64 = 1_260_000;

/// The bytes ripping `titles` of `src` writes: the decrypted files' sizes when `src` is a Blu-ray's titles/,
/// else MakeMKV's exact `bytes` (or its `size`) for every title long enough to be ripped, and for a title ripped
/// by ffmpeg (no MakeMKV size) twice its length at DVD's highest rate: the file, and the decrypted cells the
/// cell reader may write first (see `ffmpeg_title`).
pub fn estimate(src: &Path, titles: &[Value]) -> u64 {
    let copy = src.file_name().is_some_and(|n| n == "titles");
    titles
        .iter()
        .filter(|t| length_s(t) >= min_title_s())
        .map(|t| {
            if copy {
                ripped_file(src, t).and_then(|f| f.metadata().ok()).map_or(0, |m| m.len())
            } else if t["ripped_by"] == "ffmpeg" {
                2 * length_s(t) * DVD_MAX_BYTES_PER_S
            } else {
                t["bytes"].as_u64().or_else(|| t["size"].as_str().and_then(human_bytes)).unwrap_or(0)
            }
        })
        .sum()
}

/// Refuse (NoSpace) unless `out`'s filesystem has room for `titles` plus `rip.min_free_gb`. The .mkv files an
/// earlier rip left in `out` are deleted first (clear_earlier), so their space counts as free.
pub fn check_space(src: &Path, titles: &[Value], out: &Path) -> anyhow::Result<()> {
    let reuse: u64 = fs::read_dir(out)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".mkv"))
        .filter_map(|e| e.metadata().ok().filter(|m| m.is_file()))
        .map(|m| m.len())
        .sum();
    let free = capture::free_bytes(capture::existing(out))?;
    let need = estimate(src, titles) + config::get().rip.min_free_gb * GIB;
    if free + reuse < need {
        return Err(NoSpace { need, free: free + reuse, dir: out.to_path_buf() }.into());
    }
    Ok(())
}

pub fn rip(capture: &str, out: Option<&Path>) -> anyhow::Result<serde_json::Value> {
    let src = ops::image(capture)?;
    let out = out.map(Path::to_path_buf).unwrap_or_else(|| config::get().paths.staging.join(capture));
    // A complete earlier rip is reused as is (it needs no space); the folder is made only once there is room.
    if let Some(prev) = fs::read(out.join("rip.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        && complete(&prev)
    {
        return Ok(prev);
    }
    let listed = ops::disc_titles(capture);
    let titles: Vec<Value> = match &listed {
        Ok(v) => v["titles"].as_array().cloned().unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    // A partial DVD image MakeMKV cannot open: save what was read (see salvage.rs).
    if titles.is_empty()
        && let Some(why) = salvageable(capture, &src, listed.as_ref().err())
    {
        return salvage(capture, &out, &why);
    }
    let titles = match listed {
        Ok(_) => titles,
        Err(e) => return Err(e),
    };
    check_space(&src, &titles, &out)?;
    fs::create_dir_all(&out).with_context(|| format!("{}", out.display()))?;
    rip_titles(capture, &src, &titles, &out)
}

/// Why MakeMKV listed no titles of a capture whose image is a partial DVD (disc.iso with a ddrescue map and
/// unread bytes): its error, or "MakeMKV listed no titles". None: not such a capture.
fn salvageable(capture: &str, src: &Path, err: Option<&anyhow::Error>) -> Option<String> {
    if src.file_name().is_none_or(|n| n != "disc.iso") || !src.with_file_name("disc.map").is_file() {
        return None;
    }
    let sm = ops::summary(capture);
    if sm["kind"] != "dvd" || sm["last"]["unread_bytes"].as_u64().unwrap_or(0) == 0 {
        return None;
    }
    // a refusal (the image is missing) or a listing that timed out is not MakeMKV failing to open it
    if err.is_some_and(|e| e.downcast_ref::<util::Refused>().is_some() || e.downcast_ref::<util::Timeout>().is_some()) {
        return None;
    }
    Some(err.map(|e| format!("{e:#}")).unwrap_or_else(|| "MakeMKV listed no titles".into()))
}

/// Rip a partial DVD image MakeMKV could not open by remuxing its readable VOB stretches (salvage.rs) into `out`,
/// writing rip.json with `salvage`. Its files are never `complete` (no rip_index), so a later rip (after the
/// capture was resumed) salvages or rips again; filing holds it as `partial_recovery`.
fn salvage(capture: &str, out: &Path, why: &str) -> anyhow::Result<Value> {
    let t0 = Instant::now();
    let dir = ops::capture_dir(capture)?;
    let segments = salvage::plan(&dir).with_context(|| format!("MakeMKV could not open the partial image ({why}) and its readable part could not be found"))?;
    if segments.values().all(Vec::is_empty) {
        bail!("MakeMKV could not open the partial image ({why}) and no stretch of its title sets was read whole");
    }
    let bytes = salvage::estimate(&segments);
    let free = capture::free_bytes(capture::existing(out))?;
    let need = bytes + config::get().rip.min_free_gb * GIB;
    if free < need {
        return Err(NoSpace { need, free, dir: out.to_path_buf() }.into());
    }
    fs::create_dir_all(out).with_context(|| format!("{}", out.display()))?;
    clear_earlier(out)?;
    let ifo = ops::ifo_titles(capture).unwrap_or_default();
    let (files, mut info) = salvage::salvage(&dir, out, &ifo, &segments, min_title_s())?;
    let sm = ops::summary(capture);
    info["why"] = json!(why);
    info["unread_bytes"] = sm["last"]["unread_bytes"].clone();
    info["disc_bytes"] = sm["disc"]["bytes"].clone();
    let titles: Vec<Value> = ifo.iter().map(|t| json!({"dvd_title": t["dvd_title"], "length_s": t["length_s"], "chapters": t["chapters"]})).collect();
    let res = json!({"capture": capture, "out": out.to_string_lossy(), "exit": 0, "seconds": t0.elapsed().as_secs(),
                     "files": files, "failed": [], "titles": titles, "saved_msgs": 0, "salvage": info});
    capture::write_json(&out.join("rip.json"), &res)?;
    Ok(res)
}

/// Rip `titles` (disc_titles entries) of image `src` into `out`, writing out/rip.json.
pub fn rip_titles(capture: &str, src: &Path, titles: &[Value], out: &Path) -> anyhow::Result<Value> {
    let t0 = Instant::now();
    if fs::canonicalize(src).ok() == fs::canonicalize(out).ok() {
        bail!("rip output {} is the image folder itself", out.display());
    }
    clear_earlier(out)?;
    let (code, saved, failed): (i32, BTreeSet<String>, Vec<Value>);
    let entries: Vec<Option<(u32, Option<String>)>>;
    if src.file_name().is_some_and(|n| n == "titles") {
        for t in titles {
            if let Some(f) = ripped_file(src, t) {
                fs::copy(&f, out.join(f.file_name().unwrap())).with_context(|| format!("{}", f.display()))?;
            }
        }
        code = 0;
        saved = BTreeSet::new();
        // Copied under their own names: the index is disc_titles' (the capture's listing).
        entries = titles
            .iter()
            .map(|t| ripped_file(src, t).map(|_| (t["makemkv_index"].as_u64().unwrap_or(0) as u32, t["makemkv_file"].as_str().map(String::from))))
            .collect();
        failed = ops::summary(capture)["last"]["errors"].as_array().cloned().unwrap_or_default();
    } else {
        // The titles as this rip numbers them (see rip_entries).
        let listing = makemkv::info(src, min_title_s() as u32, Duration::from_secs(RIP_LISTING_S))
            .with_context(|| format!("listing {} at --minlength={}", src.display(), min_title_s()))?;
        entries = rip_entries(titles, &makemkv::titles(&listing));
        let logf = out.join("makemkv.log");
        let log = File::create(&logf)?;
        let st = Command::new(util::makemkvcon())
            .args(["-r", &format!("--minlength={}", min_title_s()), "mkv", &makemkv::source(src), "all"])
            .arg(out)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log))
            .status()
            .map_err(|e| anyhow!("makemkvcon: {e}"))?;
        let text = util::lossy(&fs::read(&logf)?);
        code = st.code().unwrap_or(-1);
        saved = saved_files(&text);
        failed = failures(&text).into_iter().map(Value::String).collect();
    }
    let mut failed = failed;
    let mut ffmpeg_files = Vec::new();
    if !src.is_dir() {
        for t in titles.iter().filter(|t| t["ripped_by"] == "ffmpeg" && length_s(t) >= min_title_s()) {
            match ffmpeg_title(capture, t, out) {
                Ok(f) => ffmpeg_files.push(f),
                Err(e) => failed.push(json!(format!("{e:#}"))),
            }
        }
    }
    let files: Vec<Value> = titles
        .iter()
        .zip(&entries)
        .filter_map(|(t, e)| {
            let (index, name) = e.as_ref()?;
            let f = output_file(out, *index, name.as_deref())?;
            let bytes = f.metadata().ok()?.len();
            Some(json!({"title": t["dvd_title"], "makemkv_index": t["makemkv_index"], "rip_index": index, "file": f.to_string_lossy(),
                        "length_s": length_s(t), "bytes": bytes, "chapters": t.get("chapters").cloned().unwrap_or(Value::Null)}))
        })
        .chain(ffmpeg_files)
        .collect();
    let res = json!({"capture": capture, "out": out.to_string_lossy(), "exit": code, "seconds": t0.elapsed().as_secs(),
                     "files": files, "failed": failed.into_iter().take(20).collect::<Vec<_>>(), "titles": titles,
                     "saved_msgs": saved.len()});
    capture::write_json(&out.join("rip.json"), &res)?;
    Ok(res)
}

/// The longest an ffmpeg rip of one DVD title may take (a 2-hour film remuxes in minutes).
const FFMPEG_RIP_S: u64 = 3 * 3600;

/// Seconds as h:mm:ss.
fn clock(s: u64) -> String {
    format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// How much shorter than the IFO's length an ffmpeg rip may come out and still be the whole title: 2%, 10 s at least.
fn short_by(ifo_s: u64, got_s: f64) -> Option<f64> {
    let missing = ifo_s as f64 - got_s;
    (missing > (0.02 * ifo_s as f64).max(10.0)).then_some(missing)
}

/// How far one ffmpeg remux got.
struct Remux {
    got: f64,
    chapters: usize,
    exit: i32,
    last: String,
}

/// Remux DVD title `n` from `src` (the image, or the cell reader's folder) into `f` with ffmpeg's dvdvideo
/// demuxer: every stream, copied. A file that does not reach `want` seconds (see `short_by`) is deleted.
fn remux(src: &crate::media::Source, env: &[(String, String)], f: &Path, want: u64) -> anyhow::Result<Remux> {
    let mut c = Command::new("ffmpeg");
    c.args(["-nostdin", "-hide_banner", "-v", "error"]).args(src.input_args(None)).args(["-map", "0", "-c", "copy", "-y"]).arg(f);
    for (k, v) in env {
        c.env(k, v);
    }
    let o = util::run(&mut c, Some(Duration::from_secs(FFMPEG_RIP_S)))?;
    let err = util::lossy(&o.stderr);
    let last = err.trim().lines().rfind(|l| !l.contains("Non-monotonic DTS")).unwrap_or("").chars().take(200).collect::<String>();
    let probe = if f.is_file() { crate::media::probe(&[f.display().to_string()], &[], 120).ok() } else { None };
    let got = probe.as_ref().and_then(|j| j.pointer("/format/duration")).and_then(crate::media::num).unwrap_or(0.0);
    let chapters = probe.as_ref().and_then(|j| j["chapters"].as_array()).map_or(0, Vec::len);
    if short_by(want, got).is_some() {
        fs::remove_file(f).ok();
    }
    Ok(Remux { got, chapters, exit: o.status.code().unwrap_or(-1), last })
}

/// What the cell reader's `misplaced` list says, for a rip's `failed`: where the image holds other sectors' data.
fn misplaced_text(n: u64, misplaced: &[Value]) -> Option<String> {
    let t = |v: &Value| v.as_f64().map_or("?".to_string(), |s| clock(s as u64));
    let parts: Vec<String> = misplaced
        .iter()
        .map(|m| {
            format!(
                "disc sectors {}-{} (title time {}-{}, {} NAV packs with another sector's address)",
                m["disc_first"], m["disc_last"], t(&m["from_s"]), t(&m["to_s"]), m["nav_packs"]
            )
        })
        .collect();
    (!parts.is_empty()).then(|| {
        format!(
            "the image of DVD title {n} holds data from the wrong sectors at {}: the drive returned other sectors' data there; read those sectors from the disc again",
            parts.join(", ")
        )
    })
}

/// Rip DVD title `t` (a disc_titles entry with `ripped_by: "ffmpeg"`, one MakeMKV skipped) with ffmpeg's dvdvideo
/// demuxer into `out` as `ffmpeg_title_NN.mkv`: every video, audio and subtitle stream with its language, and the
/// chapters, copied (`chapters` counts the file's: lsdvd's title table gives none). Its length is checked against
/// the IFO's. ffmpeg reads the image first; when that stops short (libdvdnav lost or refused: MI2 stops at 1:11:29
/// of 2:03:25, THOMAS_CROWN_AFFAIR_PANSCAN's first play jumps to a decoy title set whose IFO is invalid) the title
/// is read by its cells outside navigation (`dvdcells`) into a scratch VIDEO_TS folder under `out`, which ffmpeg
/// then rips the same way (`ffmpeg_source: "cells"`); the folder is deleted after. The cell reader also checks
/// every NAV pack's own address: where the image holds other sectors' data (both discs, captured on one drive)
/// the title is not filed, and the error names the disc sectors to read again. The rip.json entry has
/// `ripped_by: "ffmpeg"` and no `rip_index`. A rip that stops short is deleted and the error says how far it got.
fn ffmpeg_title(capture: &str, t: &Value, out: &Path) -> anyhow::Result<Value> {
    let n = t["dvd_title"].as_u64().ok_or_else(|| anyhow!("ffmpeg rip: a title without a DVD title number"))?;
    let want = length_s(t);
    let disc = ops::DiscSource::new(capture)?;
    let f = out.join(format!("ffmpeg_title_{n:02}.mkv"));
    let direct = remux(&disc.title(n as i64)?, &disc.env, &f, want)?;
    let why = t["makemkv_skipped"].as_str().unwrap_or("not listed");
    let short = |r: &Remux, how: &str| {
        format!("{how} only to {} of {} ({} missing; exit {}): {}", clock(r.got as u64), clock(want), clock((want as f64 - r.got).max(0.0) as u64), r.exit, r.last)
    };
    let (res, source, cells) = if short_by(want, direct.got).is_none() {
        (direct, "image", None)
    } else {
        let scratch = out.join(format!(".cells_title_{n:02}"));
        fs::remove_dir_all(&scratch).ok();
        let read = dvdcells::extract_in_child(&disc.image, n as u32, &scratch, &disc.env).and_then(|rep| {
            let r = remux(&crate::media::Source::Dvd { iso: scratch.clone(), title: n as u32 }, &[], &f, want)?;
            Ok((rep, r))
        });
        fs::remove_dir_all(&scratch).ok();
        let first = short(&direct, &format!("ffmpeg read DVD title {n} (MakeMKV skipped it: {why}) from the image"));
        let (rep, r) = match read {
            Ok(x) => x,
            Err(e) => bail!("{first}; read by its cells: {e:#}"),
        };
        let damage = misplaced_text(n, rep["misplaced"].as_array().map_or(&[], Vec::as_slice));
        if short_by(want, r.got).is_some() || damage.is_some() {
            fs::remove_file(&f).ok();
            let cells = if short_by(want, r.got).is_some() { short(&r, "read by its cells, ffmpeg got") } else { format!("read by its cells, ffmpeg got all {}", clock(r.got as u64)) };
            bail!("{first}; {cells}{}", damage.map(|d| format!("; {d}")).unwrap_or_default());
        }
        (r, "cells", Some(rep))
    };
    let bytes = f.metadata()?.len();
    let mut entry = json!({"title": n, "makemkv_index": null, "ripped_by": "ffmpeg", "file": f.to_string_lossy(), "length_s": want,
                           "ffmpeg_length_s": crate::media::round(res.got, 1), "bytes": bytes, "chapters": res.chapters,
                           "ffmpeg_source": source});
    if let Some(rep) = cells {
        entry["cells"] = json!({"vts": rep["vts"], "cells": rep["cells"], "sectors": rep["sectors"], "nav_packs": rep["nav_packs"]});
    }
    Ok(entry)
}

/// `rip CAPTURE [OUT]`: prints rip.json without the title list.
pub fn cli(args: &[String]) -> anyhow::Result<()> {
    let (name, out) = match args {
        [n] => (n, None),
        [n, o] => (n, Some(PathBuf::from(o))),
        _ => bail!("usage: rip CAPTURE [OUT]"),
    };
    let mut r = rip(name, out.as_deref())?;
    if let Some(o) = r.as_object_mut() {
        o.remove("titles");
    }
    println!("{}", { let mut b = Vec::new(); serde::Serialize::serialize(&r, &mut serde_json::Serializer::with_formatter(&mut b, serde_json::ser::PrettyFormatter::with_indent(b" ")))?; util::lossy(&b) });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_parsing() {
        let log = r#"MSG:5003,0,2,"Failed to save title 3 to file /o/t03.mkv","Failed to save title %1 to file %2","3","/o/t03.mkv"
MSG:5005,0,3,"Title #1 was added (as t00.mkv)","x","1","t00.mkv"
MSG:5011,0,0,"Operation successfully completed","Operation successfully completed"
"#;
        assert_eq!(failures(log), vec!["Failed to save title 3 to file /o/t03.mkv".to_string()]);
        assert!(saved_files(log).contains("t00.mkv"));
    }

    #[test]
    fn estimates_and_refuses() {
        assert_eq!(human_bytes("5.6 GB"), Some((5.6 * GIB as f64) as u64));
        assert_eq!(human_bytes("812 MB"), Some(812 << 20));
        assert_eq!(human_bytes("big"), None);
        let d = tempfile::tempdir().unwrap();
        let iso = d.path().join("disc.iso");
        let titles = vec![
            json!({"length_s": 3000, "bytes": 6_000_000_000u64, "size": "5.6 GB", "makemkv_file": "t00.mkv"}),
            json!({"length_s": 2000, "size": "1.0 GB", "makemkv_file": "t01.mkv"}),
            json!({"length_s": 30, "bytes": 9_000_000_000u64, "makemkv_file": "t02.mkv"}), // too short to rip
        ];
        assert_eq!(estimate(&iso, &titles), 6_000_000_000 + GIB);
        // A Blu-ray's decrypted titles count by their files.
        let src = d.path().join("titles");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("t00.mkv"), vec![0u8; 1000]).unwrap();
        assert_eq!(estimate(&src, &titles), 1000);
        // Far more than any test disk has free: refused with the numbers, nothing created.
        let huge = vec![json!({"length_s": 3000, "bytes": 1u64 << 60, "makemkv_file": "t00.mkv"})];
        let out = d.path().join("out");
        let e = check_space(&iso, &huge, &out).unwrap_err();
        let ns = e.downcast_ref::<NoSpace>().expect("NoSpace");
        assert!(ns.need >= 1 << 60 && ns.free < ns.need);
        assert!(e.to_string().starts_with("needs ") && e.to_string().contains("GB free"), "{e}");
        assert!(!out.exists());
    }

    #[test]
    fn copies_bluray_titles() {
        let d = tempfile::tempdir().unwrap();
        let (src, out) = (d.path().join("titles"), d.path().join("out"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&out).unwrap();
        fs::write(src.join("a_t00.mkv"), b"0123").unwrap();
        fs::write(src.join("a_t01.mkv"), b"x").unwrap();
        let titles = vec![
            json!({"makemkv_index": 0, "dvd_title": 800, "length_s": 3000, "chapters": 6, "makemkv_file": "a_t00.mkv"}),
            json!({"makemkv_index": 1, "dvd_title": 801, "length_s": 30, "makemkv_file": "a_t01.mkv"}),
        ];
        // ops::summary is another module's; only the copy and files list are checked here
        let r = std::panic::catch_unwind(|| rip_titles("X", &src, &titles, &out));
        if let Ok(Ok(r)) = r {
            assert_eq!(r["files"].as_array().unwrap().len(), 1);
        }
        assert!(out.join("a_t00.mkv").is_file());
        assert!(!out.join("a_t01.mkv").exists());
    }

    /// dr-8ug: a capture ripped before under other names. The rerun must not keep the old files, and finds
    /// MakeMKV's new files by their _tNN suffix when the volume-name prefix changed.
    #[test]
    fn rerun_clears_earlier_rip() {
        let d = tempfile::tempdir().unwrap();
        let (src, out) = (d.path().join("titles"), d.path().join("out"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&out).unwrap();
        for f in ["B1_t00.mkv", "B1_t01.mkv", "rip.json", "makemkv.log"] {
            fs::write(out.join(f), b"old").unwrap();
        }
        fs::write(out.join("notes.txt"), b"keep").unwrap();
        fs::write(src.join("a_t00.mkv"), b"0123").unwrap();
        let titles = vec![json!({"makemkv_index": 0, "dvd_title": 1, "length_s": 3000, "makemkv_file": "a_t00.mkv"})];
        let _ = std::panic::catch_unwind(|| rip_titles("X", &src, &titles, &out));
        assert!(out.join("a_t00.mkv").is_file());
        assert!(!out.join("B1_t00.mkv").exists() && !out.join("B1_t01.mkv").exists() && !out.join("makemkv.log").exists());
        assert!(out.join("notes.txt").is_file());
        assert!(rip_titles("X", &out, &titles, &out).is_err(), "never clears the image folder itself");
    }

    #[test]
    fn output_file_by_index_suffix() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("GREENWOOD_DISC_01_t03.mkv"), b"x").unwrap();
        assert_eq!(output_file(d.path(), 3, Some("B1_t03.mkv")), Some(d.path().join("GREENWOOD_DISC_01_t03.mkv")));
        assert_eq!(output_file(d.path(), 2, Some("B1_t02.mkv")), None);
        fs::write(d.path().join("other_t03.mkv"), b"x").unwrap();
        assert_eq!(output_file(d.path(), 3, None), None, "two candidates: ambiguous");
        fs::write(d.path().join("B1_t03.mkv"), b"x").unwrap();
        assert_eq!(output_file(d.path(), 3, Some("B1_t03.mkv")), Some(d.path().join("B1_t03.mkv")));
    }

    fn fixture(name: &str) -> String {
        fs::read_to_string(format!("{}/tests/fixtures/rip_index/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    /// disc_titles as ops builds it from MakeMKV's listing at --minlength=60.
    fn disc_titles(listing: &str) -> Vec<Value> {
        makemkv::titles(listing).into_iter().map(|t| serde_json::to_value(t).unwrap()).collect()
    }

    /// dr-8ug: short titles in front of the feature. disc_titles (60 s) has A1_t00 76 s, B1_t01 the 5534 s
    /// feature, C1_t02 125 s, ...; the rip at 120 s writes the feature as B1_t00 and C1_t02's title as C1_t01.
    #[test]
    fn rip_index_follows_the_rips_own_numbering() {
        let titles = disc_titles(&fixture("Greenwood_Disc_01_60.txt"));
        let rip = makemkv::titles(&fixture("Greenwood_Disc_01_120.txt"));
        let names: Vec<_> = titles.iter().map(|t| (t["dvd_title"].as_u64().unwrap(), t["length_s"].as_u64().unwrap())).collect();
        assert_eq!(names, [(1, 76), (4, 5534), (5, 125), (6, 126), (7, 85), (8, 99)]);
        let e = rip_entries(&titles, &rip);
        assert_eq!(e, vec![
            None,
            Some((0, Some("B1_t00.mkv".into()))),
            Some((1, Some("C1_t01.mkv".into()))),
            Some((2, Some("C2_t02.mkv".into()))),
            None,
            None,
        ]);
        // The files MakeMKV wrote, under another prefix than its listing gave: each title gets its own.
        let d = tempfile::tempdir().unwrap();
        for f in ["GREENWOOD_t00.mkv", "GREENWOOD_t01.mkv", "GREENWOOD_t02.mkv"] {
            fs::write(d.path().join(f), f).unwrap();
        }
        let got: Vec<_> = e.iter().map(|x| x.as_ref().and_then(|(i, _)| output_file(d.path(), *i, None))).collect();
        assert_eq!(got[1], Some(d.path().join("GREENWOOD_t00.mkv")), "the feature, not the 125 s extra");
        assert_eq!(got[2], Some(d.path().join("GREENWOOD_t01.mkv")));
        // A disc where MakeMKV's own title order differs from the DVD's: every rip title is found exactly once.
        let titles = disc_titles(&fixture("L3M0NNW1_60.txt"));
        let rip = makemkv::titles(&fixture("L3M0NNW1_120.txt"));
        let e = rip_entries(&titles, &rip);
        let mut idx: Vec<u32> = e.iter().flatten().map(|(i, _)| *i).collect();
        idx.sort();
        assert_eq!(idx, (0..rip.len() as u32).collect::<Vec<_>>());
        for (t, x) in titles.iter().zip(&e) {
            if let Some((i, _)) = x {
                let r = &rip[*i as usize];
                assert_eq!(r.dvd_title.map(u64::from), t["dvd_title"].as_u64());
                assert_eq!(r.length_s, t["length_s"].as_u64().unwrap());
            } else {
                assert!(t["length_s"].as_u64().unwrap() < min_title_s(), "{t}");
            }
        }
        // Blu-ray titles match by playlist; two disc titles claiming one rip title get neither.
        let rip = vec![makemkv::Title { makemkv_index: 0, dvd_title: None, length_s: 3000, chapters: None, size: None,
                                        bytes: None, playlist: Some("00800.mpls".into()), makemkv_file: Some("x_t00.mkv".into()), angle: None }];
        let one = json!({"length_s": 3000, "playlist": "00800.mpls", "dvd_title": null});
        assert_eq!(rip_entries(&[one.clone()], &rip), vec![Some((0, Some("x_t00.mkv".into())))]);
        assert_eq!(rip_entries(&[one.clone(), one.clone()], &rip), vec![None, None]);
        // A DVD's angles (CHARLOTTE_DISC1_4X3: title 1 three times, 2:19:24 each) pair up in order.
        let angle = |i: u32| makemkv::Title { makemkv_index: i, dvd_title: Some(1), length_s: 8364, chapters: None, size: None,
                                              bytes: None, playlist: None, makemkv_file: Some(format!("C1_t{i:02}.mkv")), angle: Some(i + 1) };
        let rip: Vec<_> = (0..3).map(angle).collect();
        let t = json!({"length_s": 8364, "dvd_title": 1});
        let e = rip_entries(&[t.clone(), t.clone(), t.clone()], &rip);
        assert_eq!(e.iter().map(|x| x.as_ref().map(|(i, _)| *i)).collect::<Vec<_>>(), [Some(0), Some(1), Some(2)]);
        assert_eq!(rip_entries(&[t.clone(), t], &rip), vec![None, None], "two of three: which is unknown");
    }

    /// dr-7gc: a title MakeMKV skipped is ripped by ffmpeg; its file counts toward a complete rip without a
    /// rip_index, its size is estimated from its length, and a rip short of the IFO's length is not the title.
    #[test]
    fn ffmpeg_titles() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("ffmpeg_title_01.mkv");
        fs::write(&f, b"0123").unwrap();
        let r = json!({"exit": 0, "failed": [], "files": [{"file": f.to_string_lossy(), "bytes": 4, "ripped_by": "ffmpeg", "title": 1}]});
        assert!(complete(&r));
        let t = json!({"dvd_title": 1, "length_s": 7405, "makemkv_index": null, "size": null, "ripped_by": "ffmpeg"});
        assert_eq!(estimate(&d.path().join("disc.iso"), &[t]), 2 * 7405 * DVD_MAX_BYTES_PER_S, "file and decrypted cells");
        assert_eq!(short_by(7405, 4289.2).map(|m| m.round()), Some(3116.0), "MI2: ffmpeg stopped at 71:29");
        assert_eq!(short_by(7405, 7404.5), None);
        assert_eq!(short_by(300, 292.0), None, "10 s at least");
        assert!(short_by(7405, 0.0).is_some(), "nothing written");
        assert_eq!(clock(4289), "1:11:29");
        // A rip folder with only ffmpeg's file: rip_entries finds no MakeMKV title for it.
        let rip = makemkv::titles(include_str!("../tests/fixtures/mi2_makemkv_info.txt"));
        let t = json!({"dvd_title": 1, "length_s": 7405, "makemkv_index": null, "ripped_by": "ffmpeg"});
        assert_eq!(rip_entries(&[t], &rip), vec![None]);
    }

    #[test]
    fn complete_rip_is_reusable() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("a_t00.mkv");
        fs::write(&f, b"0123").unwrap();
        let ok = json!({"exit": 0, "failed": [], "files": [{"file": f.to_string_lossy(), "bytes": 4, "rip_index": 0}]});
        assert!(complete(&ok));
        let mut r = ok.clone();
        r["files"][0].as_object_mut().unwrap().remove("rip_index");
        assert!(!complete(&r), "matched by disc_titles' index, before dr-8ug: ripped again");
        let mut r = ok.clone();
        r["files"] = json!([]);
        assert!(!complete(&r), "nothing ripped");
        let mut r = ok.clone();
        r["files"][0]["bytes"] = json!(5);
        assert!(!complete(&r), "size changed");
        let mut r = ok.clone();
        r["exit"] = json!(1);
        assert!(!complete(&r));
        let mut r = ok.clone();
        r["failed"] = json!(["Failed to save title 3"]);
        assert!(!complete(&r));
        fs::remove_file(&f).unwrap();
        assert!(!complete(&ok), "file gone");
    }
}
