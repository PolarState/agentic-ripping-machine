//! TheDiscDB catalogue: local copy, index by content hash. (owner: ops worker)
//!
//! TheDiscDB (https://thediscdb.com, data at github.com/TheDiscDb/data, MIT) catalogues disc pressings: for each
//! disc a ContentHash and every title MakeMKV lists, with what it is (MainMovie, Episode with season and number,
//! Extra, ...). The ContentHash is the MD5 of the sizes of the files in VIDEO_TS/ (DVD) or BDMV/STREAM/ (Blu-ray),
//! each a little-endian int64, in filename order (ops::content_hash).
//!
//!   disc-ripper discdb update     git pull the data copy, rebuild the index (daily)
//!   disc-ripper discdb build      rebuild the index only
//!   disc-ripper discdb lookup HASH
//!
//! The data copy is a blobless sparse clone holding only release.json, metadata.json and discNN.json files.
//! Everything in it is third-party data: parsed as JSON, never executed.

use crate::config;
use crate::tmdb::{g, s};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

const SPARSE: [&str; 3] = ["data/**/release.json", "data/**/metadata.json", "data/**/disc*.json"];
const DVD_FLAW: &str = "TheDiscDB's DVD episode numbers can be wrong: it pairs DVD titles by a segment map that DVDs repeat from title to title, so one disc can list the same episode on several titles.";

pub fn home() -> PathBuf {
    config::get().paths.thediscdb.clone()
}

fn repo() -> PathBuf {
    home().join("repo")
}

fn index_path() -> PathBuf {
    home().join("index.json")
}

/// A Python-literal dict string ("{'IMDB': 'tt0123'}"), which some metadata files hold, as JSON.
fn literal_dict(s: &str) -> Option<Value> {
    crate::ops::py_literal(s).filter(Value::is_object)
}

fn ids(meta: &Value) -> Value {
    let ext = match meta.get("ExternalIds") {
        Some(Value::String(s)) => literal_dict(s).unwrap_or(Value::Null),
        Some(v) => v.clone(),
        None => Value::Null,
    };
    let mut out = Map::new();
    if let Value::Object(m) = ext {
        for (k, v) in m {
            let empty = matches!(&v, Value::Null | Value::Bool(false)) || v.as_str() == Some("") || v.as_i64() == Some(0)
                || v.as_array().is_some_and(|a| a.is_empty()) || v.as_object().is_some_and(|o| o.is_empty());
            if !empty {
                out.insert(k.to_lowercase(), v);
            }
        }
    }
    Value::Object(out)
}

fn read_json(p: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
}

fn subdirs(d: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(d).map(|r| r.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.is_dir()).collect()).unwrap_or_default();
    v.sort();
    v
}

fn nonempty(v: &Value) -> bool {
    !(v.is_null() || v.as_str() == Some(""))
}

/// Rebuild index.json from the data copy.
pub fn build() -> anyhow::Result<Value> {
    let data = repo().join("data");
    let disc_re = regex::Regex::new(r"^disc\d+\.json$").unwrap();
    let mut index: Map<String, Value> = Map::new();
    let mut discs = 0usize;
    for kind_dir in subdirs(&data) {
        let kind_name = kind_dir.file_name().unwrap().to_string_lossy().into_owned();
        for item in subdirs(&kind_dir) {
            let meta = read_json(&item.join("metadata.json")).unwrap_or(json!({}));
            for rel in subdirs(&item) {
                let release = read_json(&rel.join("release.json")).unwrap_or(json!({}));
                let mut fs: Vec<PathBuf> = std::fs::read_dir(&rel)
                    .map(|r| r.filter_map(|e| e.ok().map(|e| e.path())).collect())
                    .unwrap_or_default();
                fs.retain(|p| p.file_name().is_some_and(|n| disc_re.is_match(&n.to_string_lossy())));
                fs.sort();
                for f in fs {
                    let Some(d) = read_json(&f) else { continue };
                    let h = s(&d, "ContentHash").to_uppercase();
                    if h.is_empty() {
                        continue;
                    }
                    let mut titles = Vec::new();
                    for t in d.get("Titles").and_then(Value::as_array).into_iter().flatten() {
                        let it = t.get("Item").cloned().unwrap_or(json!({}));
                        let mut m = Map::new();
                        for (k, v) in [
                            ("source_file", g(t, "SourceFile")),
                            ("duration", g(t, "Duration")),
                            ("size", g(t, "Size")),
                            ("type", g(&it, "Type")),
                            ("title", g(&it, "Title")),
                            ("season", g(&it, "Season")),
                            ("episode", g(&it, "Episode")),
                        ] {
                            if nonempty(&v) {
                                m.insert(k.into(), v);
                            }
                        }
                        titles.push(Value::Object(m));
                    }
                    let kind = if s(&meta, "Type").is_empty() { kind_name.clone() } else { s(&meta, "Type").to_string() };
                    let or = |v: Value, dflt: &str| if v.as_str().is_some_and(|x| !x.is_empty()) { v } else { json!(dflt) };
                    let entry = json!({
                        "kind": kind.to_lowercase(),
                        "title": or(g(&meta, "Title"), &item.file_name().unwrap().to_string_lossy()),
                        "year": g(&meta, "Year"), "ids": ids(&meta),
                        "release": or(g(&release, "Title"), &rel.file_name().unwrap().to_string_lossy()),
                        "release_year": g(&release, "Year"), "locale": g(&release, "Locale"),
                        "region": g(&release, "RegionCode"), "upc": g(&release, "Upc"),
                        "disc": g(&d, "Name"), "disc_index": g(&d, "Index"), "format": g(&d, "Format"),
                        "path": f.strip_prefix(&data).unwrap_or(&f).display().to_string(), "titles": titles,
                    });
                    index.entry(h).or_insert_with(|| json!([])).as_array_mut().unwrap().push(entry);
                    discs += 1;
                }
            }
        }
    }
    let commit = crate::util::run(
        Command::new("git").arg("-C").arg(repo()).args(["log", "-1", "--format=%h %cI"]),
        Some(Duration::from_secs(60)),
    )
    .map(|o| crate::util::lossy(&o.stdout).trim().to_string())
    .unwrap_or_default();
    let doc = json!({"commit": commit, "discs": discs, "index": index});
    let out = index_path();
    let tmp = out.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec(&doc)?)?;
    std::fs::rename(&tmp, &out)?;
    Ok(doc)
}

fn git(args: &[&str]) -> anyhow::Result<()> {
    let st = Command::new("git").args(args).status()?;
    if !st.success() {
        anyhow::bail!("git {}: exit {st}", args.join(" "));
    }
    Ok(())
}

/// Bring the data copy up to upstream's tip (clone it the first time), then rebuild the index.
pub fn update() -> anyhow::Result<Value> {
    std::fs::create_dir_all(home())?;
    let r = repo();
    let rs = r.display().to_string();
    if !r.join(".git").exists() {
        git(&["clone", "--filter=blob:none", "--no-checkout", "--depth", "1", "https://github.com/TheDiscDb/data.git", &rs])?;
        let mut a = vec!["-C", &rs, "sparse-checkout", "set", "--no-cone"];
        a.extend(SPARSE);
        git(&a)?;
        git(&["-C", &rs, "checkout"])?;
    } else {
        // A read-only mirror at depth 1: shallow histories never fast-forward, so fetch and move to upstream's tip.
        git(&["-C", &rs, "fetch", "-q", "--depth", "1", "origin", "main"])?;
        git(&["-C", &rs, "reset", "-q", "--hard", "origin/main"])?;
    }
    build()
}

static CACHE: Mutex<Option<(SystemTime, std::sync::Arc<Value>)>> = Mutex::new(None);

fn load_index() -> Result<std::sync::Arc<Value>, String> {
    let p = index_path();
    let mtime = std::fs::metadata(&p).and_then(|m| m.modified()).map_err(|e| format!("{e}"))?;
    let mut c = CACHE.lock().unwrap();
    if let Some((t, doc)) = c.as_ref()
        && *t == mtime {
        return Ok(doc.clone());
    }
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&p).map_err(|e| format!("{e}"))?).map_err(|e| format!("{e}"))?;
    let doc = std::sync::Arc::new(doc);
    *c = Some((mtime, doc.clone()));
    Ok(doc)
}

/// What TheDiscDB knows about this pressing, shaped for the identifier ({"match": bool, ...}). Never fails: a
/// missing hash or index is reported in the result.
pub fn lookup_value(content_hash: Option<&str>) -> Value {
    let Some(h) = content_hash.filter(|h| !h.is_empty()) else {
        return json!({"match": false, "note": "No content hash for this image (the disc's file list could not be read)."});
    };
    let doc = match load_index() {
        Ok(d) => d,
        Err(e) => {
            return json!({"match": false, "content_hash": h, "note": format!("TheDiscDB index unavailable ({e}); identify without it.")});
        }
    };
    let hits: Vec<Value> = doc.pointer("/index").and_then(|i| i.get(h.to_uppercase())).and_then(Value::as_array).cloned().unwrap_or_default();
    if hits.is_empty() {
        return json!({"match": false, "content_hash": h, "data_commit": g(&doc, "commit"),
            "note": "This pressing is not in TheDiscDB (many DVDs are not). Identify from the disc as usual."});
    }
    let mut note = String::from("TheDiscDB has this exact pressing (same files, byte for byte in size). `source_file` is the DVD title number as in disc_titles. Its identity is strong evidence; still check the main title's length against TMDb.");
    if hits.iter().any(|x| s(x, "kind") == "series" && s(x, "format").to_lowercase() == "dvd") {
        note.push(' ');
        note.push_str(DVD_FLAW);
        note.push_str(" Treat its episode numbers as leads to confirm on screen, never as confirmation.");
    }
    json!({"match": true, "content_hash": h, "data_commit": g(&doc, "commit"), "discs": hits, "note": note})
}

/// The lookup result for `hash` (always Some: see `lookup_value`, which also takes a missing hash).
#[allow(dead_code)]
pub fn lookup(hash: &str) -> Option<Value> {
    Some(lookup_value(Some(hash)))
}

pub fn cli(args: &[String]) -> anyhow::Result<()> {
    let doc = match args.first().map(String::as_str) {
        Some("update") => update()?,
        Some("build") => build()?,
        Some("lookup") if args.len() == 2 => {
            println!("{}", serde_json::to_string_pretty(&lookup_value(Some(&args[1])))?);
            return Ok(());
        }
        _ => {
            eprintln!("usage: disc-ripper discdb update | build | lookup HASH");
            std::process::exit(2);
        }
    };
    let hashes = doc.get("index").and_then(Value::as_object).map_or(0, |m| m.len());
    println!("TheDiscDB index: {} discs, {hashes} hashes, data {}", g(&doc, "discs"), s(&doc, "commit"));
    Ok(())
}
