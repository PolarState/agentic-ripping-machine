//! The tool operations on disc images, rips and the library; `call` dispatches by name. (owner: ops worker)
//!
//!   disc-ripper ops < request.json     one request {"op": ..., "args": {...}}
//!                                      -> {"ok": true, "result": ...} | {"ok": false, "error": ..., "refused": bool}
//!
//! Nothing from a request is ever put into a shell: disc labels and file names are untrusted, so every subprocess
//! gets an argument list. Library paths must resolve inside the configured sections (or staging/). Nothing here
//! writes to the library or to a disc image; the agents' answers are written by the tools into the run folder.
//!
//! A disc image is a folder under [paths] images named <LABEL>-<YYYYMMDD>-<HHMM>, holding disc.iso (a DVD image;
//! for a Blu-ray the raw, still encrypted image) and, for a Blu-ray, titles/ (the titles the capture decrypted)
//! or backup/ (a decrypted copy of the disc's files, captures before 2026-12-18), plus summary.json and disc.json
//! from the capture, and dvdcss/ (the DVD's CSS keys, cached while imaging).

use crate::config;
use crate::library;
use crate::makemkv;
use crate::media::{self, Source, num, round};
use crate::tmdb::{self, g, int_arg, s};
use crate::util::{self, Refused, lossy, refuse};
use md5::Digest;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

fn capture_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9._-]+$").unwrap())
}

fn images() -> PathBuf {
    config::get().paths.images.clone()
}

fn lib() -> PathBuf {
    config::get().paths.library.clone()
}

/// `p` made absolute with symlinks resolved as far as it exists, and `.`/`..` applied, like Python's
/// Path.resolve() (strict=False): the path need not exist.
pub fn soft_resolve(p: &Path) -> PathBuf {
    let p = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
    let mut out = PathBuf::from("/");
    for c in p.components() {
        match c {
            Component::RootDir | Component::Prefix(_) | Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => {
                out.push(n);
                if std::fs::symlink_metadata(&out).is_ok_and(|m| m.file_type().is_symlink())
                    && let Ok(r) = std::fs::canonicalize(&out) {
                    out = r;
                }
            }
        }
    }
    out
}

fn inside(p: &Path, base: &Path) -> bool {
    p == base || p.starts_with(base)
}

/// A library-relative path ("movies/X (1999)/X (1999).mkv") or a staged rip ("staging/<capture>/B1_t00.mkv")
/// -> absolute, refusing anything outside `roots` (library sections) and staging.
pub fn resolve_in(rel: &str, roots: &[String]) -> anyhow::Result<PathBuf> {
    if let Some(rest) = rel.strip_prefix("staging/") {
        let base = soft_resolve(&config::get().paths.staging);
        let p = soft_resolve(&base.join(rest));
        if inside(&p, &base) {
            return Ok(p);
        }
        return refuse(format!("{rel:?} is outside staging"));
    }
    let p = soft_resolve(&lib().join(rel.trim_start_matches('/')));
    for r in roots {
        if inside(&p, &soft_resolve(&lib().join(r))) {
            return Ok(p);
        }
    }
    refuse(format!("{rel:?} is outside {roots:?}"))
}

/// `resolve_in` the configured library sections.
pub fn resolve(rel: &str) -> anyhow::Result<PathBuf> {
    resolve_in(rel, &config::get().library.layout().paths())
}

/// The library-relative or staging/ name of a resolved path.
pub fn rel(p: &Path) -> String {
    let st = soft_resolve(&config::get().paths.staging);
    if p != st && p.starts_with(&st) {
        return format!("staging/{}", p.strip_prefix(&st).unwrap().display());
    }
    let l = lib();
    if let Ok(r) = p.strip_prefix(&l) {
        return r.display().to_string();
    }
    if let Ok(r) = p.strip_prefix(soft_resolve(&l)) {
        return r.display().to_string();
    }
    p.display().to_string()
}

/// The folder of capture `name`, refusing a name that is not a plain folder name under [paths] images.
pub fn capture_dir(name: &str) -> anyhow::Result<PathBuf> {
    let d = images().join(name);
    if !capture_re().is_match(name) || name.chars().all(|c| c == '.') || !d.is_dir() {
        return refuse(format!("no disc image {name:?} under {}", images().display()));
    }
    Ok(d)
}

/// The disc image to read for capture `name`: titles/ (Blu-ray), backup/ (older Blu-ray), or disc.iso (DVD).
pub fn image(name: &str) -> anyhow::Result<PathBuf> {
    let d = capture_dir(name)?;
    for p in [d.join("titles"), d.join("backup"), d.join("disc.iso")] {
        if p.exists() {
            return Ok(p);
        }
    }
    refuse(format!("{name:?} has no disc.iso or decrypted titles yet"))
}

/// The capture's summary.json ({} if missing or unreadable).
pub fn summary(name: &str) -> Value {
    read_json(&images().join(name).join("summary.json")).unwrap_or_else(|| json!({}))
}

fn read_json(p: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let t = e.file_type()?;
        if t.is_dir() {
            copy_tree(&e.path(), &to.join(e.file_name()))?;
        } else if t.is_file() {
            std::fs::copy(e.path(), to.join(e.file_name()))?;
        }
    }
    Ok(())
}

/// What a disc image looks like to the tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscKind {
    Dvd,
    Bluray,
}

/// A disc image ready to read: the image path, and a scratch copy of its CSS key cache (libdvdcss writes to
/// its cache, and the image is read-only). The scratch folder goes when this is dropped.
pub struct DiscSource {
    pub name: String,
    pub image: PathBuf,
    pub kind: DiscKind,
    pub env: Vec<(String, String)>,
    _tmp: tempfile::TempDir,
}

impl DiscSource {
    pub fn new(name: &str) -> anyhow::Result<DiscSource> {
        let img = image(name)?;
        let tmp = tempfile::tempdir()?;
        let keys = tmp.path().join("keys");
        let cache = images().join(name).join("dvdcss");
        if cache.is_dir() {
            copy_tree(&cache, &keys)?;
        } else {
            std::fs::create_dir(&keys)?;
        }
        let kind = if img.is_dir() { DiscKind::Bluray } else { DiscKind::Dvd };
        Ok(DiscSource {
            name: name.to_string(),
            image: img,
            kind,
            env: vec![("DVDCSS_CACHE".into(), keys.display().to_string())],
            _tmp: tmp,
        })
    }

    /// One title: a DVD title number, or a Blu-ray playlist number (00800.mpls = 800; 100000 + N for a bare
    /// stream file).
    pub fn title(&self, title: i64) -> anyhow::Result<Source> {
        if title < 0 || title > u32::MAX as i64 {
            return refuse(format!("no title {title}"));
        }
        let t = title as u32;
        Ok(match self.kind {
            DiscKind::Dvd => Source::Dvd { iso: self.image.clone(), title: t },
            DiscKind::Bluray if self.image.file_name().is_some_and(|n| n == "titles") => {
                Source::File(bd_title_file(&self.name, &self.image, t)?)
            }
            DiscKind::Bluray => Source::BdBackup { dir: self.image.clone(), playlist: t },
        })
    }
}

/// The decrypted file of a Blu-ray title in titles/: from titles/index.json, else from MakeMKV's list as the
/// capture saved it (makemkv_info.txt), matching `dvd_title`.
pub fn bd_title_file(name: &str, titles: &Path, title: u32) -> anyhow::Result<PathBuf> {
    let missing = || {
        refuse(format!(
            "no decrypted title for playlist {title}; disc_titles lists the playlists there are (a title whose stream could not be read is missing)"
        ))
    };
    if let Some(index) = read_json(&titles.join("index.json")) {
        return match index.get(title.to_string()).and_then(Value::as_str) {
            Some(f) if !f.contains('/') => Ok(titles.join(f)),
            _ => missing(),
        };
    }
    let dt = disc_titles(name)?;
    for t in dt["titles"].as_array().into_iter().flatten() {
        if t["dvd_title"].as_u64() == Some(title as u64) && t.get("unreadable").is_none()
            && let Some(f) = t["makemkv_file"].as_str().filter(|f| !f.contains('/')) {
            return Ok(titles.join(f));
        }
    }
    missing()
}

fn str_arg<'a>(a: &'a Value, k: &str) -> Option<&'a str> {
    a.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn f64_arg(a: &Value, k: &str, default: f64) -> anyhow::Result<f64> {
    match a.get(k) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => num(v).ok_or_else(|| anyhow::anyhow!("`{k}` is not a number")),
    }
}

// ---------------------------------------------------------------- scan: look where and how closely you choose

const SCAN_MAX_FRAMES: usize = 24;
const SCAN_MAX_SHEET_PX: u32 = 1920;

/// Explicit `times`, or `count` frames evenly inside [start_s, end_s] (each at the middle of its slice).
pub fn scan_times(a: &Value, duration: Option<f64>) -> anyhow::Result<Vec<f64>> {
    if let Some(t) = a.get("times").and_then(Value::as_array).filter(|t| !t.is_empty()) {
        let mut v = Vec::new();
        for x in t.iter().take(SCAN_MAX_FRAMES) {
            v.push(num(x).ok_or_else(|| anyhow::anyhow!("`times` holds a non-number"))?);
        }
        return Ok(v);
    }
    let start = f64_arg(a, "start_s", 0.0)?;
    let end = match a.get("end_s") {
        Some(v) if !v.is_null() => Some(num(v).ok_or_else(|| anyhow::anyhow!("`end_s` is not a number"))?),
        _ => duration,
    };
    let Some(end) = end else { return refuse("give end_s (or times): the length of this source is unknown") };
    if end <= start {
        return refuse(format!("end_s {end} is not after start_s {start}"));
    }
    let n = (f64_arg(a, "count", 12.0)? as i64).clamp(1, SCAN_MAX_FRAMES as i64) as usize;
    let step = (end - start) / n as f64;
    Ok((0..n).map(|i| round(start + step * (i as f64 + 0.5), 2)).collect())
}

/// scan: a contact sheet of frames from a ripped file or straight from a disc image, at the times, region and
/// size asked for; optionally a subtitle track burnt in, and OCR of every frame.
pub fn op_scan(a: &Value) -> anyhow::Result<Value> {
    let width = f64_arg(a, "width", 320.0)? as i64;
    if !(120..=960).contains(&width) {
        return refuse("width must be 120-960 px per frame");
    }
    let width = width as u32;
    let crop = media::check_crop(a.get("crop").unwrap_or(&Value::Null))?;
    let subtitle_track = match a.get("subtitle_track") {
        None | Some(Value::Null) => None,
        Some(v) => Some(num(v).ok_or_else(|| anyhow::anyhow!("`subtitle_track` is not a number"))? as u32),
    };
    let run = |src: &Source, env: &[(String, String)], duration: Option<f64>, label: String| -> anyhow::Result<Value> {
        let times = scan_times(a, duration)?;
        let cols = times.len().min(4) as u32;
        if cols * width > SCAN_MAX_SHEET_PX {
            return refuse(format!("{cols} frames across at {width} px is wider than {SCAN_MAX_SHEET_PX} px: lower width or count"));
        }
        let spec = media::ScanSpec { times, width, crop, subtitle_track, ocr: truthy(a.get("ocr")) };
        let res = media::scan(src, env, &spec)?;
        let mut out = json!({"source": label, "duration_s": duration, "width": width, "crop": crop});
        for (k, v) in res.as_object().unwrap() {
            out[k] = v.clone();
        }
        Ok(out)
    };
    if let Some(cap) = str_arg(a, "capture") {
        if a.get("title").is_none_or(Value::is_null) {
            return refuse("a disc image needs `title` (the DVD title number, from disc_titles)");
        }
        if subtitle_track.is_some() {
            return refuse("subtitle_track works on ripped files only");
        }
        let title = int_arg(a, "title")?;
        let ds = DiscSource::new(cap)?;
        let src = ds.title(title)?;
        return run(&src, &ds.env, None, format!("{cap} title {title}"));
    }
    let Some(path) = str_arg(a, "path") else {
        return refuse("give `path` (a ripped file) or `capture` + `title` (a disc image)");
    };
    let p = resolve(path)?;
    if !p.is_file() {
        return refuse(format!("{path:?} is not a file"));
    }
    run(&Source::File(p.clone()), &[], media::duration(&p), rel(&p))
}

/// speech: what is said from `start_s` to `end_s` of a ripped file or a disc image title, by local speech-to-text.
pub fn op_speech(a: &Value) -> anyhow::Result<Value> {
    let start = f64_arg(a, "start_s", 0.0)?;
    let end = match a.get("end_s") {
        Some(v) if !v.is_null() => num(v).ok_or_else(|| anyhow::anyhow!("`end_s` is not a number"))?,
        _ => return refuse("give `end_s`: speech transcribes one stretch of a title"),
    };
    if !(start >= 0.0 && end > start && end - start <= media::SPEECH_MAX_S) {
        return refuse(format!("start_s {start} to end_s {end}: give 0 <= start_s < end_s, at most {} s apart", media::SPEECH_MAX_S));
    }
    let language = str_arg(a, "language").filter(|l| !l.is_empty()).unwrap_or("auto");
    if !language.chars().all(|c| c.is_ascii_alphabetic()) || language.len() > 8 {
        return refuse(format!("language {language:?}: give a code such as en, ja, or auto"));
    }
    let (src, env, label) = if let Some(cap) = str_arg(a, "capture") {
        if a.get("title").is_none_or(Value::is_null) {
            return refuse("a disc image needs `title` (the DVD title number, from disc_titles)");
        }
        let title = int_arg(a, "title")?;
        let ds = DiscSource::new(cap)?;
        (ds.title(title)?, ds.env.clone(), format!("{cap} title {title}"))
    } else {
        let Some(path) = str_arg(a, "path") else {
            return refuse("give `path` (a ripped file) or `capture` + `title` (a disc image)");
        };
        let p = resolve(path)?;
        if !p.is_file() {
            return refuse(format!("{path:?} is not a file"));
        }
        (Source::File(p.clone()), Vec::new(), rel(&p))
    };
    let res = media::speech(&src, &env, start, end, language)?;
    let mut out = json!({"source": label, "window_s": [start, end]});
    for (k, v) in res.as_object().unwrap() {
        out[k] = v.clone();
    }
    out["note"] = json!("Speech-to-text is approximate, names most of all: a heard name is a lead to check against tmdb_season's guest_characters and overview, not a confirmation by itself.");
    Ok(out)
}

/// chapters: chapter start times of a ripped file (`path`) or of a title in a disc image (`capture` + `title`).
pub fn op_chapters(a: &Value) -> anyhow::Result<Value> {
    let (j, label) = if let Some(cap) = str_arg(a, "capture") {
        if a.get("title").is_none_or(Value::is_null) {
            return refuse("a disc image needs `title` (the DVD title number, from disc_titles)");
        }
        let title = int_arg(a, "title")?;
        let ds = DiscSource::new(cap)?;
        let src = ds.title(title)?;
        (media::probe(&src.input_args(None), &ds.env, 180)?, format!("{cap} title {title}"))
    } else {
        let Some(path) = str_arg(a, "path") else {
            return refuse("give `path` (a ripped file) or `capture` + `title` (a disc image)");
        };
        let p = resolve(path)?;
        if !p.is_file() {
            return refuse(format!("{path:?} is not a file"));
        }
        (media::probe(&[p.display().to_string()], &[], 180)?, rel(&p))
    };
    let starts: Vec<f64> = j["chapters"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| round(num(&c["start_time"]).unwrap_or(0.0), 1))
        .collect();
    let dur = round(j.pointer("/format/duration").and_then(num).unwrap_or(0.0), 1);
    let mut ends: Vec<f64> = starts.iter().skip(1).copied().collect();
    ends.push(dur);
    let lengths: Vec<f64> = starts.iter().zip(&ends).map(|(a, b)| round(b - a, 1)).collect();
    Ok(json!({"source": label, "duration_s": dur, "chapters": starts.len(), "starts_s": starts, "lengths_s": lengths}))
}

// ---------------------------------------------------------------- disc titles

/// Normal discs list in 2-17 s; a structure-protected one (INDY_LASTCRUSADE_AC) took MakeMKV 65 min.
const DISC_TITLES_S: u64 = 120;
/// A title the IFO lists but MakeMKV missed, this long, is a feature...
const IFO_MISSED_MIN_S: i64 = 3600;
/// ...and MakeMKV listing nothing this long means it found no feature.
const MAKEMKV_NO_FEATURE_S: u64 = 2400;

fn is_titles(src: &Path) -> bool {
    src.file_name().is_some_and(|n| n == "titles")
}

/// MakeMKV's robot-mode listing of the image, or what the capture saved for titles/. Err(util::Timeout) at the limit.
fn makemkv_listing(src: &Path, timeout_s: u64) -> anyhow::Result<String> {
    if is_titles(src) {
        return Ok(std::fs::read_to_string(src.parent().unwrap().join("makemkv_info.txt"))?);
    }
    makemkv::info(src, 60, Duration::from_secs(timeout_s))
}

/// disc_titles: the titles on a disc image as MakeMKV sees them (DVD title or Blu-ray playlist number, length,
/// chapters, size, MakeMKV's file name), with TheDiscDB's content hash, earlier captures of the same label and,
/// for a DVD, the disc's own title table as a cross-check.
pub fn disc_titles(name: &str) -> anyhow::Result<Value> {
    let src = image(name)?;
    let sm = summary(name);
    let stdout = match makemkv_listing(&src, DISC_TITLES_S) {
        Ok(s) => s,
        Err(e) if e.downcast_ref::<util::Timeout>().is_some() => {
            let Some(ifo) = ifo_titles(name) else {
                return refuse(format!(
                    "MakeMKV was still scanning {name:?} after {DISC_TITLES_S} s (a structure-protected disc can take an hour); identify without the title list: scan the image, the label and TMDb"
                ));
            };
            return Ok(json!({
                "capture": name, "label": g(&sm, "label"), "titles": [], "makemkv_timed_out": true, "ifo_titles": ifo,
                "content_hash": content_hash(name),
                "warning": format!("MakeMKV was still scanning after {DISC_TITLES_S} s, typical of a structure-protected disc. `ifo_titles` is the disc's own title table instead: it includes decoy titles (many of near-identical length), so judge the main feature by the label, TMDb runtime and `scan`."),
            }));
        }
        Err(e) => return Err(e),
    };
    let titles = makemkv::titles(&stdout);
    if titles.is_empty() && stdout.contains("MSG:") && !stdout.lines().any(|l| l.starts_with("TCOUNT:")) {
        let msgs: Vec<String> = stdout
            .lines()
            .filter(|l| l.starts_with("MSG:"))
            .map(|l| tmdb::head(l.splitn(5, ',').last().unwrap_or(""), 200))
            .collect();
        let last3 = &msgs[msgs.len().saturating_sub(3)..];
        anyhow::bail!("MakeMKV read no titles: {last3:?}");
    }
    let in_titles = is_titles(&src);
    // DVD titles MakeMKV lists once per angle: each entry says which angle it plays (the menus' `angle` targets).
    let multi_angle: std::collections::HashSet<u32> = titles.iter().filter(|t| t.angle.is_some_and(|a| a > 1)).filter_map(|t| t.dvd_title).collect();
    let mut out = Vec::new();
    for t in &titles {
        let mut dvd_title = t.dvd_title;
        // A bare stream file counts as a title only in titles/ (the capture decrypted it).
        if !in_titles && t.playlist.as_deref().is_some_and(|p| p.ends_with(".m2ts")) && dvd_title.is_some_and(|n| n >= 100_000) {
            dvd_title = None;
        }
        let mut e = json!({
            "makemkv_index": t.makemkv_index, "dvd_title": dvd_title, "length_s": t.length_s, "chapters": t.chapters,
            "size": t.size, "makemkv_file": t.makemkv_file,
        });
        if let Some(b) = t.bytes {
            e["bytes"] = json!(b); // exact byte size, for matching TheDiscDB's per-title sizes
        }
        if let Some(p) = &t.playlist {
            e["playlist"] = json!(p);
        }
        if let (Some(a), Some(n)) = (t.angle, t.dvd_title)
            && multi_angle.contains(&n)
        {
            e["angle"] = json!(a);
        }
        if in_titles && !t.makemkv_file.as_deref().is_some_and(|f| !f.is_empty() && src.join(f).is_file()) {
            e["unreadable"] = json!(true); // listed by MakeMKV, but its stream could not be read and decrypted whole
        }
        out.push(e);
    }
    // A DVD's titles MakeMKV skipped (navigation error), listed for an ffmpeg rip (dr-7gc).
    let ifo = if src.is_dir() { None } else { ifo_titles(name) };
    let fallback = ifo.as_deref().map(|ifo| ffmpeg_fallback(&titles, ifo, &makemkv::skipped_titles(&stdout), crate::rip::min_title_s()));
    if let Some(Ok(fb)) = &fallback {
        out.extend(fb.iter().cloned());
    }
    let last = sm.get("last").cloned().unwrap_or(Value::Null);
    let mut res = json!({
        "capture": name, "label": g(&sm, "label"), "unread_bytes": g(&last, "unread_bytes"), "titles": out,
        "content_hash": content_hash(name),
    });
    let errors = last.get("errors").filter(|e| truthy(Some(e)));
    if src.is_dir() {
        if let Some(errs) = errors {
            res["capture_errors"] = errs.clone();
            res["warning"] = json!("The capture could not read part of this disc (see `capture_errors`): a title whose stream file failed is marked `unreadable` (or, on older captures, missing from this list); it cannot be scanned or ripped. An episode that seems to be skipped in the run on this disc is most likely on it, unreadable; say so in your notes instead of calling it absent from the disc.");
        }
        res["note"] = json!("Blu-ray: `dvd_title` is the title's playlist number (00800.mpls = 800), or 100000 + the stream number for a title that is a bare stream file (00295.m2ts = 100295); give it as `title` to scan, chapters and title_text.");
    }
    let same = same_label(name, sm.get("label").and_then(Value::as_str));
    if !same.is_empty() {
        res["same_label"] = json!(same);
    }
    if let Some(ifo) = ifo {
        // Only when MakeMKV found no feature at all: copy-protected discs carry dozens of decoy film-length
        // titles that MakeMKV hides on purpose while listing the real one (Alice in Wonderland 2010).
        let mut seen: BTreeSet<Option<u32>> = titles.iter().map(|t| t.dvd_title).collect();
        if let Some(Ok(fb)) = &fallback {
            seen.extend(fb.iter().map(|t| t["dvd_title"].as_u64().map(|n| n as u32)));
        }
        let longest = titles.iter().map(|t| t.length_s).max().unwrap_or(0);
        let missed: Vec<&Value> = if longest < MAKEMKV_NO_FEATURE_S {
            ifo.iter()
                .filter(|t| !seen.contains(&t["dvd_title"].as_u64().map(|n| n as u32)) && t["length_s"].as_i64().unwrap_or(0) >= IFO_MISSED_MIN_S)
                .collect()
        } else {
            vec![]
        };
        res["ifo_titles"] = json!(ifo);
        let mut warnings = Vec::new();
        match &fallback {
            Some(Ok(fb)) if !fb.is_empty() => {
                let list: Vec<String> = fb.iter().map(|t| format!("DVD title {} ({} min)", t["dvd_title"], t["length_s"].as_u64().unwrap_or(0) / 60)).collect();
                warnings.push(format!(
                    "MakeMKV skipped {} ({}). The entries with `ripped_by: \"ffmpeg\"` are those titles, from the disc's own title table, and the rip reads them with ffmpeg instead. Treat them as any other title (scan them); `makemkv_index` is null.",
                    list.join(", "),
                    fb.iter().map(|t| t["makemkv_skipped"].as_str().unwrap_or("")).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join("; ")
                ));
            }
            Some(Err(w)) => warnings.push(w.clone()),
            _ => {}
        }
        if !missed.is_empty() {
            res["missed_by_makemkv"] = json!(missed);
            let list: Vec<String> = missed
                .iter()
                .map(|t| format!("DVD title {} ({} min)", t["dvd_title"], t["length_s"].as_i64().unwrap_or(0) / 60))
                .collect();
            warnings.push(format!(
                "The disc's own title table (IFO) lists {} that MakeMKV did not list. MakeMKV skips a title it cannot navigate, usually because of unreadable sectors on a damaged disc, and will not rip it. A long missed title is most likely the main feature.",
                list.join(", ")
            ));
        }
        if !warnings.is_empty() {
            res["warning"] = json!(warnings.join(" "));
        }
    }
    Ok(res)
}

/// More titles than this for an ffmpeg rip is a structure-protected disc's decoys, not titles MakeMKV failed on.
const FFMPEG_FALLBACK_MAX: usize = 3;

/// The DVD titles MakeMKV did not list that the rip reads with ffmpeg instead (dr-7gc), as disc_titles entries
/// (`ripped_by: "ffmpeg"`, `makemkv_index` null, length and chapters from the IFO, `makemkv_skipped`: why): those at
/// least `min_s` long that MakeMKV said it skipped for a navigation error (MSG 3015, `skipped`), and, when MakeMKV
/// lists nothing as long as 0.6 of it, an IFO title at least 0.6 of the IFO's longest. Err(warning) when that
/// finds more than FFMPEG_FALLBACK_MAX: copy-protected discs carry dozens of decoy film-length titles MakeMKV hides
/// on purpose (Alice in Wonderland 2010), and ripping them all would fill staging.
pub fn ffmpeg_fallback(listed: &[makemkv::Title], ifo: &[Value], skipped: &[(u32, u64)], min_s: u64) -> Result<Vec<Value>, String> {
    let seen: BTreeSet<u32> = listed.iter().filter_map(|t| t.dvd_title).collect();
    let listed_longest = listed.iter().map(|t| t.length_s).max().unwrap_or(0);
    let ifo_longest = ifo.iter().filter_map(|t| t["length_s"].as_u64()).max().unwrap_or(0);
    let picked: Vec<Value> = ifo
        .iter()
        .filter_map(|t| {
            let n = t["dvd_title"].as_u64()? as u32;
            let len = t["length_s"].as_u64()?;
            if seen.contains(&n) || len < min_s {
                return None;
            }
            let why = if skipped.iter().any(|s| s.0 == n) {
                "navigation error, MakeMKV message 3015"
            } else if len as f64 >= 0.6 * ifo_longest as f64 && (listed_longest as f64) < 0.6 * len as f64 {
                "not listed by MakeMKV"
            } else {
                return None;
            };
            Some(json!({"makemkv_index": null, "dvd_title": n, "length_s": len, "chapters": t["chapters"], "size": null,
                        "makemkv_file": null, "ripped_by": "ffmpeg", "makemkv_skipped": why}))
        })
        .collect();
    if picked.len() > FFMPEG_FALLBACK_MAX {
        let nums: Vec<String> = picked.iter().map(|t| t["dvd_title"].to_string()).collect();
        return Err(format!(
            "MakeMKV left out {} long titles the disc's title table lists (DVD titles {}): too many to be titles it failed on, most likely a copy-protected disc's decoys; none of them is ripped.",
            picked.len(),
            nums.join(", ")
        ));
    }
    Ok(picked)
}

fn op_disc_titles(a: &Value) -> anyhow::Result<Value> {
    let Some(name) = a.get("capture").and_then(Value::as_str) else { anyhow::bail!("missing `capture`") };
    disc_titles(name)
}

/// Titles from the disc's IFO tables (lsdvd), which MakeMKV does not need to navigate: a cross-check on its list.
/// `vts` is the title's title set, read from VIDEO_TS.IFO where lsdvd does not print it. None when lsdvd cannot
/// read the image.
pub fn ifo_titles(name: &str) -> Option<Vec<Value>> {
    let img = image(name).ok()?;
    let out = util::run(Command::new("lsdvd").arg("-Oy").arg(&img), Some(Duration::from_secs(60))).ok()?;
    let text = lossy(&out.stdout);
    let at = text.find("lsdvd = {")?; // libdvdread may print warnings first
    let d = py_literal(text[at..].split_once('=')?.1)?;
    let mut titles = lsdvd_titles(&d)?;
    if titles.iter().any(|t| t["vts"].as_u64().is_none()) {
        crate::salvage::fill_title_sets(&mut titles, &crate::salvage::image_title_sets(&img));
    }
    Some(titles)
}

/// The title entries of lsdvd's -Oy output (parsed). `vts` is null when lsdvd does not print it (0.20 does not).
fn lsdvd_titles(d: &Value) -> Option<Vec<Value>> {
    Some(
        d["track"]
            .as_array()?
            .iter()
            .map(|t| {
                json!({
                    "dvd_title": num(&t["ix"]).unwrap_or(0.0) as i64,
                    "length_s": num(&t["length"]).unwrap_or(0.0) as i64,
                    "chapters": t.get("chapter").and_then(Value::as_array).map_or(0, |c| c.len()),
                    "vts": g(t, "vts"),
                })
            })
            .collect(),
    )
}

/// A Python literal (dicts, lists, tuples, quoted strings, numbers, True/False/None), as lsdvd -Oy prints and
/// some TheDiscDB files store, parsed into JSON. None if it is not one.
pub fn py_literal(text: &str) -> Option<Value> {
    struct P<'a> {
        s: &'a [u8],
        i: usize,
    }
    impl P<'_> {
        fn ws(&mut self) {
            while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
                self.i += 1;
            }
        }
        fn eat(&mut self, c: u8) -> bool {
            self.ws();
            if self.s.get(self.i) == Some(&c) {
                self.i += 1;
                true
            } else {
                false
            }
        }
        fn value(&mut self) -> Option<Value> {
            self.ws();
            match *self.s.get(self.i)? {
                b'{' => {
                    self.i += 1;
                    let mut m = Map::new();
                    loop {
                        if self.eat(b'}') {
                            return Some(Value::Object(m));
                        }
                        let k = match self.value()? {
                            Value::String(s) => s,
                            other => other.to_string(),
                        };
                        if !self.eat(b':') {
                            return None;
                        }
                        let v = self.value()?;
                        m.insert(k, v);
                        if !self.eat(b',') {
                            return self.eat(b'}').then_some(Value::Object(m));
                        }
                    }
                }
                c @ (b'[' | b'(') => {
                    let close = if c == b'[' { b']' } else { b')' };
                    self.i += 1;
                    let mut v = Vec::new();
                    loop {
                        if self.eat(close) {
                            return Some(Value::Array(v));
                        }
                        v.push(self.value()?);
                        if !self.eat(b',') {
                            return self.eat(close).then_some(Value::Array(v));
                        }
                    }
                }
                q @ (b'\'' | b'"') => {
                    self.i += 1;
                    let mut out = Vec::new();
                    while let Some(&c) = self.s.get(self.i) {
                        self.i += 1;
                        if c == q {
                            return Some(Value::String(String::from_utf8_lossy(&out).into_owned()));
                        }
                        if c == b'\\' {
                            let e = *self.s.get(self.i)?;
                            self.i += 1;
                            out.push(match e {
                                b'n' => b'\n',
                                b't' => b'\t',
                                other => other,
                            });
                        } else {
                            out.push(c);
                        }
                    }
                    None
                }
                _ => {
                    let st = self.i;
                    while self.i < self.s.len() && (self.s[self.i].is_ascii_alphanumeric() || b"+-._".contains(&self.s[self.i])) {
                        self.i += 1;
                    }
                    let w = std::str::from_utf8(&self.s[st..self.i]).ok()?;
                    match w {
                        "True" => Some(Value::Bool(true)),
                        "False" => Some(Value::Bool(false)),
                        "None" => Some(Value::Null),
                        _ => {
                            if let Ok(n) = w.parse::<i64>() {
                                Some(json!(n))
                            } else {
                                w.parse::<f64>().ok().map(|f| json!(f))
                            }
                        }
                    }
                }
            }
        }
    }
    let mut p = P { s: text.as_bytes(), i: 0 };
    p.value()
}

/// TheDiscDB's ContentHash of a set of files: MD5 of their sizes, each a little-endian int64, in filename order.
pub fn hash_sizes(files: &[(String, u64)]) -> Option<String> {
    if files.is_empty() {
        return None;
    }
    let mut v: Vec<&(String, u64)> = files.iter().collect();
    v.sort();
    let mut h = md5::Md5::new();
    for (_, size) in v {
        h.update((*size as i64).to_le_bytes());
    }
    Some(h.finalize().iter().map(|b| format!("{b:02X}")).collect())
}

/// The files directly in /BDMV/STREAM of a raw Blu-ray image, with their sizes (libudfread).
fn bd_stream_sizes(iso: &Path) -> Option<Vec<(String, u64)>> {
    let img = crate::udf::Image::open(iso).ok()?;
    let files = img.walk().ok()?;
    Some(
        files
            .into_iter()
            .filter_map(|(p, size)| {
                let name = p.to_uppercase().strip_prefix("/BDMV/STREAM/")?.to_string();
                (!name.contains('/') && size >= 0).then_some((name, size as u64))
            })
            .collect(),
    )
}

/// TheDiscDB's ContentHash of a disc image: MD5 of the sizes of the files directly in VIDEO_TS/ (DVD) or
/// BDMV/STREAM/ (Blu-ray), in filename order. None when the image's file list cannot be read.
pub fn content_hash(name: &str) -> Option<String> {
    let src = image(name).ok()?;
    let files: Vec<(String, u64)> = match src.file_name()?.to_str()? {
        "backup" => std::fs::read_dir(src.join("BDMV/STREAM"))
            .ok()?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| Some((e.file_name().to_string_lossy().to_uppercase(), e.metadata().ok()?.len())))
            .collect(),
        "titles" => bd_stream_sizes(&src.parent()?.join("disc.iso"))?,
        _ => {
            let out = util::run(Command::new("7z").args(["l", "-slt"]).arg(&src), Some(Duration::from_secs(120))).ok()?;
            let text = lossy(&out.stdout);
            let mut listed: Vec<(String, u64)> = Vec::new();
            let mut cur: HashMap<String, String> = HashMap::new();
            for line in text.lines().chain(std::iter::once("")) {
                if line.trim().is_empty() {
                    if let Some(p) = cur.get("Path")
                        && cur.get("Folder").map(String::as_str) != Some("+") {
                        listed.push((p.to_uppercase(), cur.get("Size").and_then(|s| s.parse().ok()).unwrap_or(0)));
                    }
                    cur.clear();
                } else if let Some((k, v)) = line.split_once(" = ") {
                    cur.insert(k.to_string(), v.to_string());
                }
            }
            let mut files = vec![];
            for folder in ["VIDEO_TS/", "BDMV/STREAM/"] {
                let depth = folder.matches('/').count();
                files = listed.iter().filter(|(p, _)| p.starts_with(folder) && p.matches('/').count() == depth).cloned().collect();
                if !files.is_empty() {
                    break;
                }
            }
            files
        }
    };
    hash_sizes(&files)
}

/// Earlier disc images with the same label: the same disc inserted again, or another disc of a set that reuses
/// one label. A different filesystem UUID or size means a different disc. Only images made before this one; with
/// what the identifier concluded about each.
pub fn same_label(name: &str, label: Option<&str>) -> Vec<Value> {
    let Some(label) = label.filter(|l| !l.is_empty()) else { return vec![] };
    let imgs = images();
    let ident = |d: &Path| read_json(&d.join("disc.json")).unwrap_or_else(|| json!({}));
    let mine = ident(&imgs.join(name));
    let started = s(&mine, "started").to_string();
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&imgs)
        .map(|r| r.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.join("summary.json").is_file()).collect())
        .unwrap_or_default();
    dirs.sort();
    let mut out = Vec::new();
    for d in dirs {
        let dn = d.file_name().unwrap().to_string_lossy().into_owned();
        if dn == name || !capture_re().is_match(&dn) {
            continue;
        }
        let Some(sm) = read_json(&d.join("summary.json")) else { continue };
        let other = ident(&d);
        let os = s(&other, "started");
        if s(&sm, "label") != label || os.is_empty() || os >= started.as_str() {
            continue;
        }
        let mut e = json!({"capture": dn, "same_disc": g(&other, "ID_FS_UUID") == g(&mine, "ID_FS_UUID") && g(&other, "bytes") == g(&mine, "bytes")});
        if let Some(j) = read_json(&d.join("identify.json")) {
            let j = j.get("identification").cloned().unwrap_or(j);
            e["identified_as"] = json!({"kind": g(&j, "kind"), "title": g(&j, "title"), "year": g(&j, "year"), "season": g(&j, "season"), "confidence": g(&j, "confidence")});
        }
        if let Some(j) = read_json(&d.join("episodes.json")) {
            let j = j.get("episodes").cloned().unwrap_or(j);
            let map: Vec<Value> = j["titles"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|t| {
                    let numbers = if truthy(t.get("numbers")) { g(t, "numbers") } else { json!([g(t, "first"), g(t, "last")]) };
                    json!({"title": g(t, "title"), "numbers": numbers, "confirmed": g(t, "confirmed")})
                })
                .collect();
            e["episode_map"] = json!(map);
        }
        out.push(e);
    }
    out
}

// ---------------------------------------------------------------- title_text

const TT_MAX_TITLES: usize = 12;

/// Total matched characters of difflib's SequenceMatcher (no junk) between a and b.
fn matched_chars(a: &[u8], b: &[u8]) -> usize {
    fn longest(a: &[u8], b: &[u8], alo: usize, ahi: usize, blo: usize, bhi: usize) -> (usize, usize, usize) {
        let (mut bi, mut bj, mut bk) = (alo, blo, 0);
        let mut prev = vec![0usize; bhi - blo + 1];
        let mut cur = vec![0usize; bhi - blo + 1];
        for (i, &ai) in a.iter().enumerate().take(ahi).skip(alo) {
            for j in blo..bhi {
                let k = if ai == b[j] { prev[j - blo] + 1 } else { 0 };
                cur[j - blo + 1] = k;
                if k > bk {
                    bi = i + 1 - k;
                    bj = j + 1 - k;
                    bk = k;
                }
            }
            std::mem::swap(&mut prev, &mut cur);
            // prev[x]: length of the match ending at a[i], b[blo + x - 1].
            cur.iter_mut().for_each(|v| *v = 0);
        }
        (bi, bj, bk)
    }
    let mut total = 0;
    let mut stack = vec![(0, a.len(), 0, b.len())];
    while let Some((alo, ahi, blo, bhi)) = stack.pop() {
        if alo >= ahi || blo >= bhi {
            continue;
        }
        let (i, j, k) = longest(a, b, alo, ahi, blo, bhi);
        if k > 0 {
            total += k;
            stack.push((alo, i, blo, j));
            stack.push((i + k, ahi, j + k, bhi));
        }
    }
    total
}

/// difflib's SequenceMatcher(None, a, b).ratio() for short strings.
pub fn seq_ratio(a: &str, b: &str) -> f64 {
    let t = a.len() + b.len();
    if t == 0 {
        return 1.0;
    }
    2.0 * matched_chars(a.as_bytes(), b.as_bytes()) as f64 / t as f64
}

const MATCH_MIN: f64 = 0.88;

/// How well `needle` appears somewhere in `hay` (both normalized: only a-z0-9): 1.0 for the whole line, else (for
/// needles of 8+ characters) the best similarity of a same-length window, OCR dropping and swapping letters.
/// Windows that cannot reach MATCH_MIN are skipped, so a result below it is only "no match".
pub fn partial(needle: &str, hay: &str) -> f64 {
    if needle.is_empty() || hay.is_empty() {
        return 0.0;
    }
    if needle == hay {
        return 1.0;
    }
    let n = needle.len();
    if n < 8 {
        return 0.0; // short names fuzzy-match too much ("the fan" in "the battle")
    }
    let idx = |c: u8| if c.is_ascii_digit() { (c - b'0') as usize + 26 } else { (c.wrapping_sub(b'a') as usize).min(35) };
    let mut want = [0i32; 36];
    for c in needle.bytes() {
        want[idx(c)] += 1;
    }
    let hb = hay.as_bytes();
    let w = n.min(hb.len());
    let mut have = [0i32; 36];
    for &c in &hb[..w] {
        have[idx(c)] += 1;
    }
    let mut best = 0.0f64;
    let windows = if hb.len() >= n { hb.len() - n + 1 } else { 1 };
    for i in 0..windows {
        if i > 0 {
            have[idx(hb[i - 1])] -= 1;
            have[idx(hb[i + w - 1])] += 1;
        }
        let inter: i32 = want.iter().zip(&have).map(|(a, b)| (*a).min(*b)).sum();
        if 2.0 * inter as f64 / (n + w) as f64 + 1e-12 < MATCH_MIN {
            continue; // quick_ratio bound
        }
        best = best.max(seq_ratio(needle, &hay[i..i + w]));
    }
    best
}

struct Cand {
    kind: &'static str,
    nz: String,
    label: String,
    key: String,
    full: bool,
}

/// title_text: read the opening minutes of several titles of a disc image with OCR, and match what is read
/// against TMDb's episode titles and credits for the show.
pub fn op_title_text(a: &Value) -> anyhow::Result<Value> {
    let mut titles = Vec::new();
    for t in a.get("titles").and_then(Value::as_array).into_iter().flatten() {
        titles.push(num(t).ok_or_else(|| anyhow::anyhow!("`titles` holds a non-number"))? as i64);
    }
    if titles.is_empty() || titles.len() > TT_MAX_TITLES {
        return refuse(format!("give `titles`, 1-{TT_MAX_TITLES} DVD title numbers"));
    }
    let Some(capture) = a.get("capture").and_then(Value::as_str) else { anyhow::bail!("missing `capture`") };
    let (start, end, step) = (f64_arg(a, "start_s", 0.0)?, f64_arg(a, "end_s", 180.0)?, f64_arg(a, "step", 1.0)?);
    if !(0.0 <= start && start < end && end <= 900.0 && (0.5..=30.0).contains(&step)) {
        return refuse("start_s/end_s within 0-900 s; step 0.5-30 s");
    }
    let mut cands: Vec<Cand> = Vec::new();
    if truthy(a.get("id")) {
        let sid = int_arg(a, "id")?;
        let mut seasons: Vec<i64> = a.get("seasons").and_then(Value::as_array).into_iter().flatten().filter_map(|x| num(x).map(|f| f as i64)).collect();
        if seasons.is_empty() {
            let n = tmdb::get(&format!("tv/{sid}"), &[])?.get("number_of_seasons").and_then(Value::as_i64).filter(|n| *n > 0).unwrap_or(1);
            seasons = (1..=n.min(12)).collect();
        }
        let split = Regex::new(r"[:()\[\]]|\bPart\b").unwrap();
        let numbered = Regex::new(r"^episode\d+$").unwrap();
        for se in seasons {
            let Ok(sr) = tmdb::season(&json!({"id": sid, "season": se})) else { continue };
            for e in sr["episodes"].as_array().into_iter().flatten() {
                let key = format!("s{se:02}e{:02}", e["episode"].as_i64().unwrap_or(0));
                let name = s(e, "title").to_string();
                let mut parts: BTreeSet<String> = split.split(&name).map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect();
                parts.insert(name.clone());
                for part in parts {
                    let nz = library::norm(&part);
                    if nz.len() >= 4 && !numbered.is_match(&nz) {
                        cands.push(Cand { kind: "episode title", nz, label: name.clone(), key: key.clone(), full: part == name });
                    }
                }
                for (role, field) in [("writer", "writers"), ("director", "directors"), ("guest star", "guest_stars")] {
                    for person in e[field].as_array().into_iter().flatten().filter_map(Value::as_str) {
                        if person.split_whitespace().count() >= 2 {
                            cands.push(Cand { kind: role, nz: library::norm(person), label: person.into(), key: key.clone(), full: true });
                        }
                    }
                }
            }
        }
        // A part of a title shared by several episodes ("Starbright" in Starbright (1)-(3)) pins none of them.
        let mut owners: HashMap<String, BTreeSet<String>> = HashMap::new();
        for c in cands.iter().filter(|c| c.kind == "episode title") {
            owners.entry(c.nz.clone()).or_default().insert(c.key.clone());
        }
        cands.retain(|c| c.kind != "episode title" || c.full || owners[&c.nz].len() == 1);
    }
    let one = |t: i64| -> (Value, Option<Value>) {
        let res = DiscSource::new(capture).and_then(|ds| {
            let src = ds.title(t)?;
            media::ocr_sweep(&src, &ds.env, start, end, step, 480)
        });
        let res = match res {
            Ok(r) => r,
            Err(e) => return (json!({"title": t, "error": tmdb::head(&format!("{e:#}"), 300)}), None),
        };
        if let Some(err) = res.get("error") {
            return (json!({"title": t, "error": err}), None);
        }
        let stats = json!({"frames": g(&res, "frames"), "ocr_calls": g(&res, "ocr_calls"), "seconds": g(&res, "seconds")});
        let lines = res["lines"].as_array().cloned().unwrap_or_default();
        let mut found: Vec<((&str, &str), Value)> = Vec::new();
        for ln in &lines {
            let hay = library::norm(s(ln, "text"));
            for c in &cands {
                let sc = partial(&c.nz, &hay);
                if sc >= MATCH_MIN {
                    let k = (c.kind, c.label.as_str());
                    let pos = found.iter().position(|(fk, _)| *fk == k);
                    let better = pos.is_none_or(|p| sc > found[p].1["score"].as_f64().unwrap_or(0.0));
                    if better {
                        let v = json!({"kind": c.kind, "name": c.label, "score": round(sc, 2), "time_s": g(ln, "time_s"),
                            "read": tmdb::head(s(ln, "text"), 120), "episodes": []});
                        match pos {
                            Some(p) => found[p].1 = v,
                            None => found.push((k, v)),
                        }
                    }
                }
            }
        }
        // Every episode the name is credited on: a person credited on many episodes pins none of them.
        for (k, v) in found.iter_mut() {
            let eps: BTreeSet<&str> = cands.iter().filter(|c| (c.kind, c.label.as_str()) == *k).map(|c| c.key.as_str()).collect();
            v["episodes"] = json!(eps);
        }
        let mut ms: Vec<Value> = found.into_iter().map(|(_, v)| v).collect();
        ms.sort_by(|x, y| {
            let kx = (s(x, "kind") != "episode title", -x["score"].as_f64().unwrap_or(0.0), x["episodes"].as_array().map_or(0, |e| e.len()));
            let ky = (s(y, "kind") != "episode title", -y["score"].as_f64().unwrap_or(0.0), y["episodes"].as_array().map_or(0, |e| e.len()));
            kx.partial_cmp(&ky).unwrap_or(std::cmp::Ordering::Equal)
        });
        ms.truncate(12);
        (json!({"title": t, "text": lines, "matches": ms}), Some(stats))
    };
    let workers = config::get().tools.workers.max(1);
    let mut results: Vec<Option<(Value, Option<Value>)>> = vec![None; titles.len()];
    let next = std::sync::atomic::AtomicUsize::new(0);
    let slots = std::sync::Mutex::new(&mut results);
    std::thread::scope(|sc| {
        for _ in 0..workers.min(titles.len()) {
            sc.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if i >= titles.len() {
                        break;
                    }
                    let r = one(titles[i]);
                    slots.lock().unwrap()[i] = Some(r);
                }
            });
        }
    });
    let mut stats = Map::new();
    let mut out = Vec::new();
    for (t, r) in titles.iter().zip(results) {
        let (v, st) = r.unwrap();
        if let Some(st) = st {
            stats.insert(t.to_string(), st);
        }
        out.push(v);
    }
    Ok(json!({
        "capture": capture, "window_s": [start, end], "step_s": step, "stats": stats, "candidates": cands.len(), "titles": out,
        "note": "OCR is approximate: a match is a lead, so check the `read` text yourself. An episode-title match on a title card confirms that episode; a person confirms one only if TMDb credits them on that episode alone (`episodes` lists every episode they are credited on). Dated captions and place names in `text` place episodes with no titles of their own.",
    }))
}

// ---------------------------------------------------------------- dispatch

/// The op names, as the tools know them.
#[allow(dead_code)]
pub const OPS: [&str; 11] = ["library_list", "library_tree", "tmdb_search", "tmdb_details", "tmdb_season", "scan", "title_text", "disc_titles", "chapters", "library_order", "speech"];

/// Run one op. Err(util::Refused) for a request it will not carry out.
pub fn call(op: &str, args: &Value) -> anyhow::Result<Value> {
    let empty = json!({});
    let a = if args.is_object() { args } else { &empty };
    match op {
        "library_list" => library::list(a),
        "library_tree" => crate::layout::tree(a),
        "tmdb_search" => tmdb::search(a),
        "tmdb_details" => tmdb::details(a),
        "tmdb_season" => tmdb::season(a),
        "scan" => op_scan(a),
        "title_text" => op_title_text(a),
        "disc_titles" => op_disc_titles(a),
        "chapters" => op_chapters(a),
        "speech" => op_speech(a),
        "menus" => crate::menus::op(a),
        "library_order" => library::order(a),
        _ => refuse(format!("unknown op {op:?}")),
    }
}

/// The JSON reply for an op's outcome: {"ok": true, "result"} or {"ok": false, "error", "refused"}.
pub fn reply(res: anyhow::Result<Value>) -> Value {
    match res {
        Ok(v) => json!({"ok": true, "result": v}),
        Err(e) => match e.downcast_ref::<Refused>() {
            Some(r) => json!({"ok": false, "error": r.0, "refused": true}),
            None => json!({"ok": false, "error": format!("{e:#}"), "refused": false}),
        },
    }
}

pub fn cli(_args: &[String]) -> anyhow::Result<()> {
    let mut input = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut input)?;
    let res = serde_json::from_str::<Value>(&input).map_err(anyhow::Error::from).and_then(|req| {
        let Some(op) = req.get("op").and_then(Value::as_str) else { anyhow::bail!("the request has no `op`") };
        call(op, req.get("args").unwrap_or(&json!({})))
    });
    println!("{}", reply(res));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluray_content_hash() {
        // MADMEN_OFFLINE_TEST's BDMV/STREAM, as libudfread lists it; the Python tool gave this hash.
        let sizes: [(&str, u64); 24] = [
            ("00004.M2TS", 227328), ("00005.M2TS", 72923136), ("00006.M2TS", 6365184), ("00007.M2TS", 7127040),
            ("00153.M2TS", 50964480), ("00225.M2TS", 675840), ("00239.M2TS", 804864), ("00240.M2TS", 356352),
            ("00241.M2TS", 29534208), ("00242.M2TS", 331776), ("00243.M2TS", 411648), ("00249.M2TS", 135770112),
            ("00282.M2TS", 1222656), ("00283.M2TS", 675840), ("00290.M2TS", 10326484992), ("00291.M2TS", 10216833024),
            ("00292.M2TS", 10333495296), ("00293.M2TS", 10332211200), ("00294.M2TS", 2840573952), ("00295.M2TS", 3339350016),
            ("00272.M2TS", 1050624), ("00273.M2TS", 1050624), ("00274.M2TS", 1050624), ("00275.M2TS", 227328),
        ];
        let v: Vec<(String, u64)> = sizes.iter().map(|(n, s)| (n.to_string(), *s)).collect();
        assert_eq!(hash_sizes(&v).as_deref(), Some("A191DD5563594ECC74893AE1E4FF4408"));
    }

    #[test]
    fn ratio_matches_difflib() {
        // Values from Python's difflib.SequenceMatcher(None, a, b).ratio().
        assert!((seq_ratio("katalynzsigmond", "katalynzsigitgo") - 0.8).abs() < 1e-9);
        assert!((seq_ratio("abcd", "bcda") - 0.75).abs() < 1e-9);
        assert!((seq_ratio("starbright", "starbrlght") - 0.9).abs() < 1e-9);
        assert_eq!(partial("starbright", "partonestarbrightfallingstar"), 1.0);
        assert_eq!(partial("thefan", "thebattle"), 0.0);
    }

    /// dr-7gc: MI2's film (DVD title 1, 2:03:25) skipped by MakeMKV with message 3015 is listed for ffmpeg;
    /// THOMAS_CROWN_AFFAIR_PANSCAN, where MakeMKV lists nothing, the same; decoys are not; a listed title never is.
    #[test]
    fn ffmpeg_fallback_titles() {
        let ifo = |l: &[(u64, u64)]| l.iter().map(|&(n, s)| json!({"dvd_title": n, "length_s": s, "chapters": 2, "vts": 1})).collect::<Vec<_>>();
        let mi2 = include_str!("../tests/fixtures/mi2_makemkv_info.txt");
        let listed = makemkv::titles(mi2);
        let table = ifo(&[(1, 7405), (2, 0), (3, 312), (4, 398), (6, 868), (7, 38)]);
        let fb = ffmpeg_fallback(&listed, &table, &makemkv::skipped_titles(mi2), 120).unwrap();
        assert_eq!(fb.len(), 1);
        assert_eq!(fb[0]["dvd_title"], json!(1));
        assert_eq!(fb[0]["length_s"], json!(7405));
        assert_eq!(fb[0]["ripped_by"], json!("ffmpeg"));
        assert!(fb[0]["makemkv_index"].is_null());
        assert!(fb[0]["makemkv_skipped"].as_str().unwrap().contains("3015"));
        // The same disc without message 3015: title 1 is still found, MakeMKV listing nothing near its length.
        let fb = ffmpeg_fallback(&listed, &table, &[], 120).unwrap();
        assert_eq!(fb.iter().map(|t| t["dvd_title"].as_u64().unwrap()).collect::<Vec<_>>(), [1]);
        assert_eq!(fb[0]["makemkv_skipped"], json!("not listed by MakeMKV"));
        let tc = include_str!("../tests/fixtures/thomas_crown_makemkv_info.txt");
        let fb = ffmpeg_fallback(&makemkv::titles(tc), &ifo(&[(1, 6801), (2, 0), (3, 0)]), &makemkv::skipped_titles(tc), 120).unwrap();
        assert_eq!(fb.iter().map(|t| t["dvd_title"].as_u64().unwrap()).collect::<Vec<_>>(), [1]);
        // MakeMKV lists the film: titles it left out are not ripped (decoys), and a skipped short title neither.
        let film = vec![makemkv::Title { makemkv_index: 0, dvd_title: Some(5), length_s: 6000, chapters: None, size: None,
                                         bytes: None, playlist: None, makemkv_file: Some("t00.mkv".into()), angle: None }];
        assert!(ffmpeg_fallback(&film, &ifo(&[(1, 5990), (2, 5995), (5, 6000), (6, 30)]), &[(6, 30)], 120).unwrap().is_empty());
        // Many long titles left out with nothing listed: decoys, refused with a warning.
        let many = ifo(&(1..=8).map(|n| (n, 6000 + n)).collect::<Vec<_>>());
        let e = ffmpeg_fallback(&[], &many, &[], 120).unwrap_err();
        assert!(e.contains("decoys"), "{e}");
    }

    #[test]
    fn lsdvd_literal() {
        let t = "{\n 'device' : '/x.iso',\n 'vmg_id' : \"DVDVIDEO-VMG\",\n 'track' : [\n {\n 'ix' : 1,\n 'length' : 5895.967,\n 'vts_id' : \"DVDVIDEO-VTS\" },\n { 'ix' : 2, 'length' : 0.500, 'chapter' : [ { 'ix' : 1 } ] } ],\n 'longest_track' : 1\n}";
        let v = py_literal(t).unwrap();
        assert_eq!(v["track"][0]["length"], json!(5895.967));
        assert_eq!(v["track"][1]["chapter"].as_array().unwrap().len(), 1);
        // lsdvd 0.20 prints vts_id but no vts number: null until VIDEO_TS.IFO fills it in
        let mut titles = lsdvd_titles(&v).unwrap();
        assert_eq!(titles[0], json!({"dvd_title": 1, "length_s": 5895, "chapters": 0, "vts": null}));
        crate::salvage::fill_title_sets(&mut titles, &std::collections::BTreeMap::from([(1, 1), (2, 3)]));
        assert_eq!((titles[0]["vts"].clone(), titles[1]["vts"].clone()), (json!(1), json!(3)));
    }

    #[test]
    fn tinfo() {
        let info = "TCOUNT:2\nTINFO:0,8,0,\"6\"\nTINFO:0,9,0,\"0:48:15\"\nTINFO:0,16,0,\"00686.mpls\"\nTINFO:0,27,0,\"t00.mkv\"\nTINFO:1,9,0,\"0:23:19\"\nTINFO:1,16,0,\"00295.m2ts\"\n";
        let t = makemkv::titles(info);
        assert_eq!(t[0].dvd_title, Some(686));
        assert_eq!(t[0].length_s, 2895);
        assert_eq!(t[1].dvd_title, Some(100295));
    }
}
