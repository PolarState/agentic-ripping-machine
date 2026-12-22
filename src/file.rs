//! Filing plan and apply: names, splitting multi-episode titles, extras. (owner: ops worker)
//!
//!   disc-ripper file RUN_DIR [--apply]
//!
//! The plan is written to RUN_DIR/filing.json first. A disc is filed whole or not at all: anything uncertain
//! (identity below 0.8, an episode title below 0.8, a destination that already exists, a mapped title that was
//! not ripped) holds the whole disc in staging with the reasons, for a person or the reviewer agent.
//!
//! Where things go is the library's layout (`[library]` sections with roles and the naming patterns, src/layout.rs);
//! the defaults below.
//! Films:  <movies|kids_movies>/<Title (Year)>/<Title (Year)>.mkv, the other titles in its extras/.
//!         A bonus disc (no title at least 0.6 of the film's runtime) files every title in the film's extras/
//!         (the existing film's folder if it is in the library), not held as already_exists. When the film is
//!         a loose file in the section, the extras are planned for a folder named as the file and the disc is
//!         held `film_not_in_folder` with the move of the file into it (a library file: a person decides).
//!         kids_movies when the US certification is G or PG and a genre is Animation or Family.
//! Series: <tv|kids_tv>/<Show (Year)>/Season NN/<Show (Year)> - sNNeMM - <Episode>.mkv. An existing folder of the
//!         show is reused. A title holding several episodes is cut at the map's start chapters (stream copy, every
//!         track kept, each episode keeps its own chapter marks). Unmapped titles go to the show's extras/; a title
//!         as long as all the mapped episodes together (a play-all) is not filed. kids_tv for TV-Y, TV-Y7, TV-G, TV-PG.
//! Extras: <folder>/<extras_folder>/<name>.mkv, named by the identifier's description (`extras` in its answers;
//!         the disc's name in front when two clash), else <disc name>_tNN (MakeMKV's suffix). The disc's name is
//!         its volume label, or the capture folder's name when the label is generic (DVD_VIDEO, D1, ...).
//! Not on TMDb: with `identify.file_unlisted`, a disc the agent named from the disc itself goes under its title
//!         and year by the movie pattern (no TMDb id), several programs as "<Title> - <part>.mkv" in one folder,
//!         duplicate titles discarded (`plan_unlisted`); off, it is held `not_on_tmdb`.
//! Nothing is overwritten. Every move is logged in filing.json with source, destination and size.

use crate::config;
use crate::layout::{self, Vars, clean_value};
use crate::library;
use crate::media::{self, num, round};
use crate::tmdb::{self, g, s, show};
use anyhow::Context;
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Below this (identity or an episode map) a plan is held (`filing.min_confidence`).
pub fn confident() -> f64 {
    config::get().filing.min_confidence
}

fn extras() -> &'static str {
    &config::get().library.extras_folder
}

/// A title as a file name: "Star Wars: Episode II" -> "Star Wars - Episode II".
pub fn clean(name: &str) -> String {
    let colon = Regex::new(r"\s*:\s*").unwrap();
    let n = colon.replace_all(name, " - ");
    let n: String = n.chars().filter(|c| !r#"\/*?"<>|"#.contains(*c)).collect();
    n.trim_matches(|c| c == ' ' || c == '.').to_string()
}

fn stem(f: &str) -> String {
    Path::new(f).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

fn conf(v: &Value, k: &str) -> f64 {
    v.get(k).and_then(num).unwrap_or(0.0)
}

fn len_s(f: &Value) -> f64 {
    f.get("length_s").and_then(num).unwrap_or(0.0)
}

fn read_json(p: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
}

fn plan_movie(ident: &Value, files: &[Value]) -> anyhow::Result<Value> {
    let id = tmdb::int_arg(ident, "tmdb_id")?;
    let d = tmdb::get(&format!("movie/{id}"), &[("append_to_response", "release_dates".into())])?;
    let rd: String = s(&d, "release_date").chars().take(4).collect();
    let year = if rd.is_empty() { ident.get("year").filter(|y| !y.is_null()).map(show).unwrap_or_default() } else { rd };
    let certs: BTreeSet<String> = tmdb::us_certifications(&d).into_iter().collect();
    let genres: BTreeSet<&str> = d["genres"].as_array().into_iter().flatten().map(|x| s(x, "name")).collect();
    let lib = &config::get().library;
    let kids = lib.kids_split
        && certs.iter().any(|c| lib.kids_movie_certifications.contains(c))
        && (genres.contains("Animation") || genres.contains("Family"));
    let l = config::get().library.layout();
    let mut vars = Vars::new();
    vars.insert("title".into(), clean_value(s(&d, "title")));
    vars.insert("year".into(), year.clone());
    vars.insert("tmdb".into(), id.to_string());
    vars.insert("imdb".into(), s(&d, "imdb_id").to_string());
    let genre_names: Vec<String> = d["genres"].as_array().into_iter().flatten().map(|x| s(x, "name").to_string()).collect();
    let dest = layout::movie_dest(&l, config::get().library_out(), kids, &vars, &genre_names)?;
    let section = dest.section.as_str();
    let runtime = d.get("runtime").and_then(num).unwrap_or(0.0) * 60.0;
    // The film already in this section under any file name (Radarr's quality suffixes, an ID tag on the folder).
    let existing = library::film_in_section(
        &config::get().library_out().join(&dest.lookup),
        &library::Film { title: s(&d, "title"), year: year.parse().ok(), tmdb: Some(id), imdb: d.get("imdb_id").and_then(Value::as_str) },
    )
    .map(|e| (e.strip_prefix(config::get().library_out()).unwrap_or(&e).display().to_string(), e.is_dir()));
    let unreadable = s(ident, "notes").trim_start().to_uppercase().starts_with("MAIN FEATURE UNREADABLE");
    let extras_only = ident.get("extras_only").and_then(Value::as_bool).unwrap_or(false);
    let (folder, moves, holds) = movie_moves(files, runtime, unreadable, extras_only, &dest.folder, &dest.dst, s(&d, "title"), existing.as_ref().map(|(p, d)| (p.as_str(), *d)));
    let bonus = !moves.iter().any(|m| s(m, "what") == "main feature");
    let mut p = json!({"kind": "movie", "folder": folder, "section": section, "moves": moves, "hold": holds});
    if bonus {
        p["extras_only"] = json!(true);
    }
    Ok(p)
}

/// The title that is the film: the one nearest TMDb's runtime among those at least 0.6 of it; with no runtime,
/// the longest. None when no title is that long: an extras-only (bonus) disc, or one whose feature was not ripped.
/// A play-all of a title's own parts is never the film (Die Another Day disc 2: title 2's 4893 s entry is its
/// seven featurettes of 389-1465 s back to back, longer than 0.6 of the film's 133 minutes).
fn feature_title(files: &[Value], runtime: f64) -> Option<usize> {
    let candidates = (0..files.len()).filter(|&i| !play_all_of_parts(files, i));
    if runtime <= 0.0 {
        return candidates.reduce(|best, i| if len_s(&files[i]) > len_s(&files[best]) { i } else { best });
    }
    candidates
        .filter(|&i| len_s(&files[i]) >= 0.6 * runtime)
        .reduce(|best, i| if (len_s(&files[i]) - runtime).abs() < (len_s(&files[best]) - runtime).abs() { i } else { best })
}

/// File `i` is the other entries MakeMKV listed for the same DVD title (a title of several PGCs) back to back:
/// at least two of them, shorter, adding up to its length within 1% (5 s at least).
fn play_all_of_parts(files: &[Value], i: usize) -> bool {
    let t = g(&files[i], "title");
    if t.is_null() {
        return false;
    }
    let parts: Vec<f64> = (0..files.len()).filter(|&j| j != i && g(&files[j], "title") == t).map(|j| len_s(&files[j])).filter(|&l| l > 0.0 && l < len_s(&files[i])).collect();
    let sum: f64 = parts.iter().sum();
    parts.len() >= 2 && (sum - len_s(&files[i])).abs() <= (0.01 * len_s(&files[i])).max(5.0)
}

/// A film disc's moves and holds, and the folder they go in. `existing`: the film already in the target section
/// (library-relative path, whether it is a folder). A disc holding the film files it as the main feature and the
/// rest as its extras, held `already_exists` when the film is there. A disc with no title near the film's length
/// is its bonus disc: every title goes to the film's extras folder (the existing film's folder when it has one),
/// which duplicates nothing; so is a disc the identifier calls `extras_only` (it read the disc's menus), whatever
/// its titles' lengths. When the identifier says the main feature was unreadable, the titles go the same way
/// but the disc is held `not_ripped`, so the film is not left out unnoticed.
#[allow(clippy::type_complexity, clippy::too_many_arguments)]
fn movie_moves(
    files: &[Value],
    runtime: f64,
    unreadable: bool,
    extras_only: bool,
    folder: &str,
    dst: &str,
    title: &str,
    existing: Option<(&str, bool)>,
) -> (String, Vec<Value>, Vec<Value>) {
    let mut holds = vec![];
    let mut moves = vec![];
    let main = if extras_only { None } else { feature_title(files, runtime) };
    let folder = match (main, existing) {
        (None, Some((have, true))) => have.to_string(),
        // The film is a loose file in the section: its extras belong in a folder of its own, named as the file is,
        // which the file has to move into first (Jellyfin attaches a folder's extras only to the video in it).
        (None, Some((have, false))) => {
            let p = Path::new(have);
            let own = p.with_extension("").display().to_string();
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let into = format!("{own}/{name}");
            holds.push(hold(
                "film_not_in_folder",
                format!(
                    "{title} is in the library as the loose file {have}, not in a folder of its own, so extras filed beside it \
                     would not be attached to it; move it to {into} (a library file: needs your yes), then file this disc into {own}/{}",
                    extras()
                ),
                None,
                json!({"existing": have, "folder": own, "move": {"src": have, "dst": into}}),
            ));
            own
        }
        _ => folder.to_string(),
    };
    if let Some(m) = main {
        if let Some((have, _)) = existing {
            holds.push(hold("already_exists", format!("{title} is already in the library as {have}"), files[m].get("title"), json!({"dst": dst, "existing": have})));
        }
        moves.push(json!({"src": g(&files[m], "file"), "dst": dst, "what": "main feature", "title": g(&files[m], "title")}));
    } else if unreadable {
        holds.push(hold(
            "not_ripped",
            format!("the main feature of {title} was not ripped (unreadable on the disc); only extras were"),
            None,
            json!({"what": "main feature"}),
        ));
    }
    for (i, f) in files.iter().enumerate() {
        if Some(i) != main {
            moves.push(json!({"src": g(f, "file"), "dst": format!("{folder}/{}/{}.mkv", extras(), stem(s(f, "file"))), "what": "extra", "title": g(f, "title")}));
        }
    }
    (folder, moves, holds)
}

/// What filing a disc TMDb does not list needs: `[identify]` and the library (from the settings; tests build it).
pub struct Unlisted<'a> {
    /// `identify.file_unlisted`: file such discs; off, they are held as `not_on_tmdb`.
    pub file: bool,
    /// Below this the plan is held `low_confidence` (and goes to the reviewer like any other).
    pub threshold: f64,
    /// `identify.unlisted_section`: a section path; empty: movies or kids_movies by the agent's kids call.
    pub section: &'a str,
    pub layout: &'a layout::Layout,
    /// Where the library is written (filing's destinations are relative to it).
    pub root: &'a Path,
    pub kids_split: bool,
    pub extras_folder: &'a str,
}

/// The identifier named the disc from the disc itself but found it on neither TMDb nor TheDiscDB: a movie or
/// series answer without a TMDb id, with `unlisted` (its searches, rejected candidates, kids call, parts).
pub fn unlisted_answer(ident: &Value) -> bool {
    let kind = s(ident, "kind");
    (kind == "movie" || kind == "series") && ident["unlisted"].is_object() && !s(ident, "title").trim().is_empty()
}

/// "Title (Year)", or the title alone when the agent gave no year.
fn title_year(ident: &Value) -> String {
    let title = s(ident, "title").trim();
    match ident.get("year").filter(|y| !y.is_null() && show(y) != "0" && !show(y).is_empty()) {
        Some(y) => format!("{title} ({})", show(y)),
        None => title.to_string(),
    }
}

/// Two ripped titles that are the same program, which a DVD can play from two title entries (PD_BRAHMS titles 1
/// and 2: the same VOBs, 5 chapter marks and 1, MKVs 226 bytes apart): the same length (within 1 s) and size
/// (within 0.02%, at least 64 KiB), and, when both files are there to read, the same stream hashes (ffmpeg,
/// every packet of every stream). PD_BRAHMS title 5 has the same picture with other audio: 0.27% smaller, kept.
fn same_program(a: &Value, b: &Value) -> bool {
    let size = |f: &Value| f.get("bytes").and_then(Value::as_u64).unwrap_or(0);
    let (x, y) = (size(a), size(b));
    if x == 0 || y == 0 || (len_s(a) - len_s(b)).abs() > 1.0 || x.abs_diff(y) > (x / 5000).max(64 << 10) {
        return false;
    }
    let (pa, pb) = (Path::new(s(a, "file")), Path::new(s(b, "file")));
    if !(pa.is_file() && pb.is_file()) {
        return true;
    }
    match (stream_hash(pa), stream_hash(pb)) {
        (Some(ha), Some(hb)) => ha == hb,
        _ => false,
    }
}

/// MD5 of every stream's packets (ffmpeg's streamhash muxer): equal for two files holding the same streams
/// whatever their container metadata (chapters, UIDs).
fn stream_hash(p: &Path) -> Option<String> {
    let o = crate::util::run(Command::new("ffmpeg").args(["-v", "error", "-i"]).arg(p).args(["-map", "0", "-c", "copy", "-f", "streamhash", "-hash", "md5", "-"]), None).ok()?;
    (o.status.success() && !o.stdout.is_empty()).then(|| crate::util::lossy(&o.stdout))
}

/// The plan for a disc TMDb does not list (`unlisted_answer`). Off (`c.file` false): held `not_on_tmdb`, the hold
/// naming the agent's title. A series is held the same way when on (there is no episode list to name its
/// episodes). A program: filed under the agent's title and year by the movie pattern, without a TMDb id, in
/// `c.section` or the movies/kids_movies section. Its programs are `unlisted.parts` (else the longest title): one
/// is the main file; several go into the one folder, each as "<Title> - <part name>.mkv" (not starting with the
/// folder's "Title (Year)", so Jellyfin lists each as its own item instead of grouping them as versions of one).
/// A title that is the same program as one already placed (`same_program`) is discarded; the others are extras.
pub fn plan_unlisted(ident: &Value, files: &[Value], c: &Unlisted) -> anyhow::Result<Value> {
    let u = &ident["unlisted"];
    let kind = s(ident, "kind");
    let named = title_year(ident);
    let details = json!({"title": g(ident, "title"), "year": g(ident, "year"), "kind": kind, "suggested": named});
    if !c.file {
        let h = hold(
            "not_on_tmdb",
            format!("the agent identified the disc as {named} ({kind}), which TMDb does not list; not filed because [identify] file_unlisted is off"),
            None,
            details,
        );
        return Ok(json!({"kind": kind, "moves": [], "hold": [h], "unlisted": true}));
    }
    if kind == "series" {
        let h = hold(
            "not_on_tmdb",
            format!("the agent identified the disc as the series {named}, which TMDb does not list; a series is not filed without TMDb's episode list"),
            None,
            details,
        );
        return Ok(json!({"kind": kind, "moves": [], "hold": [h], "unlisted": true}));
    }
    let title = s(ident, "title").trim();
    let year = ident.get("year").filter(|y| !y.is_null()).map(show).unwrap_or_default();
    let kids = c.kids_split && u.get("kids").and_then(Value::as_bool) == Some(true);
    let mut vars = Vars::new();
    vars.insert("title".into(), clean_value(title));
    vars.insert("year".into(), if year == "0" { String::new() } else { year.clone() });
    let dest = if c.section.is_empty() {
        layout::movie_dest(c.layout, c.root, kids, &vars, &[])?
    } else {
        anyhow::ensure!(
            c.layout.sections.iter().any(|x| x.path == c.section),
            "identify.unlisted_section {:?} is not a section in library.sections",
            c.section
        );
        layout::movie_dest_in(c.layout, c.root, c.section.to_string(), &vars, &[])?
    };
    let mut holds = vec![];
    let mut moves = vec![];
    let by_title = |t: &Value| files.iter().position(|f| show(&g(f, "title")) == show(t));
    // The programs, in the agent's order: (file index, part name).
    let mut parts: Vec<(usize, String)> = vec![];
    for p in u["parts"].as_array().into_iter().flatten() {
        match by_title(&g(p, "title")) {
            Some(i) => parts.push((i, clean(s(p, "name")))),
            None => holds.push(hold("not_ripped", format!("title {} ({}) was not ripped", show(&g(p, "title")), s(p, "name")), p.get("title"), json!({"what": "part"}))),
        }
    }
    // No parts named: the longest title (within 1 s), the one with the most chapter marks among those (PD_BRAHMS:
    // title 1, 1277 s and 5 chapters, over title 2, 1278 s and 1).
    let longest = files.iter().map(len_s).fold(0.0, f64::max);
    let chapters = |f: &Value| f.get("chapters").and_then(Value::as_u64).unwrap_or(0);
    if parts.is_empty()
        && let Some(i) = (0..files.len()).filter(|i| len_s(&files[*i]) >= longest - 1.0).reduce(|a, b| if chapters(&files[b]) > chapters(&files[a]) { b } else { a })
    {
        parts.push((i, String::new()));
    }
    // A title repeating a program already placed is discarded (never one repeating an extra: two trailers can
    // share a length and nearly a size).
    let dup_of = |i: usize, kept: &[usize]| kept.iter().copied().find(|k| *k != i && same_program(&files[*k], &files[i]));
    let discard = |i: usize, k: usize| json!({"src": g(&files[i], "file"), "discard": true, "what": format!("duplicate of title {}", show(&g(&files[k], "title"))), "title": g(&files[i], "title")});
    let mut kept: Vec<usize> = vec![];
    let mut placed: Vec<(usize, String)> = vec![];
    let mut seen: Vec<usize> = vec![];
    for (i, name) in &parts {
        if seen.contains(i) {
            continue;
        }
        seen.push(*i);
        match dup_of(*i, &kept) {
            Some(k) => moves.push(discard(*i, k)),
            None => {
                kept.push(*i);
                placed.push((*i, name.clone()));
            }
        }
    }
    let ctitle = clean(title);
    for (n, (i, name)) in placed.iter().enumerate() {
        let f = &files[*i];
        if placed.len() == 1 {
            moves.push(json!({"src": g(f, "file"), "dst": dest.dst, "what": "main feature", "title": g(f, "title")}));
        } else {
            let part = if name.is_empty() { format!("Part {}", n + 1) } else { name.clone() };
            moves.push(json!({"src": g(f, "file"), "dst": format!("{}/{ctitle} - {part}.mkv", dest.folder), "what": "part", "part": part, "title": g(f, "title")}));
        }
    }
    for i in (0..files.len()).filter(|i| !seen.contains(i)) {
        match dup_of(i, &kept) {
            Some(k) => moves.push(discard(i, k)),
            None => moves.push(json!({"src": g(&files[i], "file"), "dst": format!("{}/{}/{}.mkv", dest.folder, c.extras_folder, stem(s(&files[i], "file"))), "what": "extra", "title": g(&files[i], "title")})),
        }
    }
    let film = library::Film { title, year: year.parse().ok().filter(|y| *y > 0), tmdb: None, imdb: None };
    if let Some(e) = library::film_in_section(&c.root.join(&dest.lookup), &film) {
        let have = e.strip_prefix(c.root).unwrap_or(&e).display().to_string();
        holds.push(hold("already_exists", format!("{named} is already in the library as {have}"), None, json!({"dst": dest.dst, "existing": have})));
    }
    if conf(ident, "confidence") < c.threshold {
        holds.insert(
            0,
            hold(
                "low_confidence",
                format!("identity confidence {} below {} (not on TMDb)", show(&g(ident, "confidence")), c.threshold),
                None,
                json!({"what": "identity", "confidence": g(ident, "confidence"), "threshold": c.threshold}),
            ),
        );
    }
    Ok(json!({"kind": "movie", "folder": dest.folder, "section": dest.section, "moves": moves, "hold": holds, "unlisted": true}))
}

fn plan_series(ident: &Value, eps: &Value, files: &[Value]) -> anyhow::Result<Value> {
    let sid = tmdb::int_arg(ident, "tmdb_id")?;
    let d = tmdb::get(&format!("tv/{sid}"), &[])?;
    let cr = tmdb::get(&format!("tv/{sid}/content_ratings"), &[])?;
    let lib = &config::get().library;
    let kids = lib.kids_split
        && cr["results"].as_array().into_iter().flatten().any(|r| s(r, "iso_3166_1") == tmdb::region() && lib.kids_tv_ratings.iter().any(|k| k == s(r, "rating")));
    let fy: String = s(&d, "first_air_date").chars().take(4).collect();
    let year = if fy.is_empty() { ident.get("year").filter(|y| !y.is_null()).map(show).unwrap_or_default() } else { fy };
    let l = lib.layout();
    let mut vars = Vars::new();
    vars.insert("show".into(), clean_value(s(&d, "name")));
    vars.insert("show_year".into(), year.clone());
    vars.insert("tmdb".into(), sid.to_string());
    if l.episode_pattern.contains("{tvdb") || l.episode_pattern.contains("{imdb") {
        let x = tmdb::get(&format!("tv/{sid}/external_ids"), &[]).unwrap_or_default();
        vars.insert("tvdb".into(), x.get("tvdb_id").and_then(Value::as_i64).map(|v| v.to_string()).unwrap_or_default());
        vars.insert("imdb".into(), s(&x, "imdb_id").to_string());
    }
    let genres: Vec<String> = d["genres"].as_array().into_iter().flatten().map(|x| s(x, "name").to_string()).collect();
    // An existing folder of the show (looked for in the library as read) is reused, else a new one.
    let folder = match layout::existing_show(&l, &config::get().paths.library, s(&d, "name")) {
        Some(f) => f,
        None => layout::show_folder(&l, config::get().library_out(), kids, &vars, &genres)?,
    };
    let group = Regex::new(r"group ([0-9a-f]{24})").unwrap().captures(s(eps, "order")).map(|m| m[1].to_string());
    // A rip's files by title number (the last one wins, as a dict would).
    let mut by_file: HashMap<String, &Value> = HashMap::new();
    for f in files {
        by_file.insert(g(f, "title").to_string(), f);
    }
    let mut names: HashMap<(i64, i64), String> = HashMap::new();
    let mut loaded: BTreeSet<i64> = BTreeSet::new();
    let (mut holds, mut moves): (Vec<Value>, Vec<Value>) = (vec![], vec![]);
    let mut mapped: BTreeSet<String> = BTreeSet::new();
    for t in eps["titles"].as_array().into_iter().flatten() {
        let season = [t.get("season"), ident.get("season")]
            .into_iter()
            .flatten()
            .filter_map(num)
            .find(|n| *n != 0.0)
            .unwrap_or(1.0) as i64;
        if loaded.insert(season) {
            let mut a = json!({"id": sid, "season": season});
            if let Some(gid) = &group {
                a["group"] = json!(gid);
            }
            match tmdb::season(&a) {
                Ok(r) => {
                    for e in r["episodes"].as_array().into_iter().flatten() {
                        names.insert((season, e["episode"].as_i64().unwrap_or(0)), s(e, "title").to_string());
                    }
                }
                Err(e) => holds.push(hold("no_episode_list", format!("no TMDb episode list for season {season}: {e:#}"), None, json!({"season": season}))),
            }
        }
        let nums: Vec<i64> = match t.get("numbers").and_then(Value::as_array).filter(|a| !a.is_empty()) {
            Some(a) => a.iter().filter_map(num).map(|n| n as i64).collect(),
            None => {
                let first = tmdb::int_arg(t, "first")?;
                let last = tmdb::int_arg(t, "last")?;
                (first..=last).collect()
            }
        };
        let tkey = g(t, "title").to_string();
        let title_shown = show(&g(t, "title"));
        let Some(f) = by_file.get(&tkey) else {
            holds.push(hold("not_ripped", format!("title {title_shown} (episodes {nums:?}) was not ripped"), t.get("title"), json!({"episodes": nums})));
            continue;
        };
        mapped.insert(tkey);
        if conf(t, "confidence") < confident() {
            holds.push(hold(
                "low_confidence",
                format!("title {title_shown}: episode confidence {} below {}", show(&g(t, "confidence")), confident()),
                t.get("title"),
                json!({"what": "episodes", "confidence": g(t, "confidence"), "threshold": confident()}),
            ));
        }
        let dsts: Vec<String> = nums
            .iter()
            .map(|n| {
                let mut v = vars.clone();
                v.insert("season".into(), season.to_string());
                v.insert("episode".into(), n.to_string());
                v.insert("episode_title".into(), names.get(&(season, *n)).map(|x| clean(x)).unwrap_or_default());
                layout::episode_dst(&l, &folder, &v)
            })
            .collect::<anyhow::Result<_>>()?;
        // An episode already filed under another name (Sonarr's suffixes, another episode-title spelling).
        for (n, dst) in nums.iter().zip(&dsts) {
            if let Some(e) = library::episode_in_show(&config::get().library_out().join(&folder), season, *n) {
                let have = e.strip_prefix(config::get().library_out()).unwrap_or(&e).display().to_string();
                if have != *dst {
                    holds.push(hold("already_exists", format!("s{season:02}e{n:02} is already in the library as {have}"), t.get("title"), json!({"dst": dst, "existing": have})));
                }
            }
        }
        let starts = t.get("start_chapters").and_then(Value::as_array).filter(|a| !a.is_empty());
        if nums.len() == 1 {
            moves.push(json!({"src": g(f, "file"), "dst": dsts[0], "what": "episode", "title": g(t, "title")}));
        } else if let Some(sc) = starts.filter(|a| a.len() == nums.len()) {
            moves.push(json!({"src": g(f, "file"), "split_chapters": sc, "dsts": dsts, "what": "episodes", "title": g(t, "title")}));
        } else {
            holds.push(hold(
                "missing_split_points",
                format!("title {title_shown} holds {} episodes but has no start chapters for each", nums.len()),
                t.get("title"),
                json!({"episodes": nums}),
            ));
        }
    }
    let mapped_s: f64 = files.iter().filter(|f| mapped.contains(&g(f, "title").to_string())).map(len_s).sum();
    for f in files {
        if mapped.contains(&g(f, "title").to_string()) {
            continue;
        }
        if mapped.len() >= 2 && (len_s(f) - mapped_s).abs() <= 0.03 * mapped_s {
            moves.push(json!({"src": g(f, "file"), "discard": true, "what": "play-all (the mapped episodes back to back)", "title": g(f, "title")}));
        } else {
            moves.push(json!({"src": g(f, "file"), "dst": format!("{folder}/{}/{}.mkv", extras(), stem(s(f, "file"))), "what": "extra", "title": g(f, "title")}));
        }
    }
    holds.extend(disagreement_holds(eps, "episode map"));
    Ok(json!({"kind": "series", "folder": folder, "moves": moves, "hold": holds}))
}

/// A reason a plan is held, for a person, the reviewer agent and notifications:
/// `{"kind": ..., "message": ..., "title": <DVD title or null>, "details": {...}}`. Kinds:
/// - `nothing_ripped`, `not_identified`
/// - `not_on_tmdb`: the agent named the disc (`details.suggested`) but TMDb does not list it, and
///   `identify.file_unlisted` is off (or it is a series). A person's call.
/// - `low_confidence`: the identity or a title's episode map is below CONFIDENT. The only kind the reviewer agent
///   may clear.
/// - `database_disagrees`: what the agent read on the disc contradicts TMDb or TheDiscDB. Always a person's call.
/// - `not_ripped`: a mapped title has no ripped file. `rip_failed`: MakeMKV failed on part of the disc, or ffmpeg
///   could not read whole a title MakeMKV skipped (rip.rs `ffmpeg_title`).
/// - `no_episode_list`: TMDb gave no episode list. `missing_split_points`: several episodes, no start chapters.
/// - `already_exists`: a destination is already in the library (filing never overwrites), or the film's folder
///   (same TMDb id, or title and year) in the target section, or the episode in the show's season folder, under
///   any file name. `details`: `dst`, and `existing` when the copy there has another name.
/// - `reviewer_rejected`, `unconfirmed_episodes`: set by the pipeline after a review.
/// - `partial_recovery`: MakeMKV could not open a partial DVD image, and the rip is what was salvaged from its
///   readable VOB stretches (rip.json `salvage`); the message gives the recovered length of each title.
/// - `staging_space`: set by the pipeline when staging has no room for the rip (not started). `details`:
///   `need_bytes`, `free_bytes`, `dir`.
///
/// A plan held only for `already_exists` does not keep its rips in staging (the pipeline deletes them).
pub fn hold(kind: &str, message: impl Into<String>, title: Option<&Value>, details: Value) -> Value {
    json!({"kind": kind, "message": message.into(), "title": title.cloned().unwrap_or(Value::Null), "details": details})
}

/// The kinds of a plan's holds.
pub fn hold_kinds(p: &Value) -> Vec<String> {
    p["hold"].as_array().into_iter().flatten().map(|h| s(h, "kind").to_string()).collect()
}

/// The holds' messages, for text.
pub fn hold_messages(p: &Value) -> Vec<String> {
    p["hold"].as_array().into_iter().flatten().map(|h| s(h, "message").to_string()).collect()
}

/// `database_disagrees` holds from an agent answer's `disagreements`.
pub fn disagreement_holds(answer: &Value, who: &str) -> Vec<Value> {
    answer["disagreements"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|d| {
            let t = d.get("title").filter(|t| !t.is_null());
            let at = t.map(|t| format!("title {}: ", show(t))).unwrap_or_default();
            hold(
                "database_disagrees",
                format!("{at}the disc shows {} but the database says {} ({who})", s(d, "seen"), s(d, "database")),
                t,
                d.clone(),
            )
        })
        .collect()
}

/// Every destination a move writes.
pub fn destinations(mv: &Value) -> Vec<String> {
    if let Some(d) = mv.get("dsts").and_then(Value::as_array).filter(|a| !a.is_empty()) {
        return d.iter().filter_map(Value::as_str).map(String::from).collect();
    }
    mv.get("dst").and_then(Value::as_str).filter(|d| !d.is_empty()).map(|d| vec![d.to_string()]).unwrap_or_default()
}

/// The filing plan for a run folder (identify.json, episodes.json) and its rip (rip.json's result).
pub fn plan(run_dir: &Path, rip: &Value) -> anyhow::Result<Value> {
    let ident = read_json(&run_dir.join("identify.json")).unwrap_or_else(|| json!({}));
    let eps = read_json(&run_dir.join("episodes.json")).unwrap_or_else(|| json!({}));
    let files: Vec<Value> = rip["files"].as_array().cloned().unwrap_or_default();
    let kind = s(&ident, "kind");
    let has_id = ident.get("tmdb_id").is_some_and(|v| !v.is_null() && v.as_str() != Some("") && v.as_i64() != Some(0));
    let mut p = if files.is_empty() {
        json!({"kind": g(&ident, "kind"), "moves": [], "hold": [hold("nothing_ripped", "nothing was ripped", None, json!({}))]})
    } else if !has_id && unlisted_answer(&ident) {
        let cfg = config::get();
        let l = cfg.library.layout();
        let c = Unlisted {
            file: cfg.identify.file_unlisted,
            threshold: cfg.identify.unlisted_threshold(&cfg.filing),
            section: &cfg.identify.unlisted_section,
            layout: &l,
            root: cfg.library_out(),
            kids_split: cfg.library.kids_split,
            extras_folder: extras(),
        };
        let mut p = plan_unlisted(&ident, &files, &c)?;
        p["hold"].as_array_mut().unwrap().extend(disagreement_holds(&ident, "identity"));
        p
    } else if !(kind == "movie" || kind == "series") || !has_id {
        json!({"kind": g(&ident, "kind"), "moves": [], "hold": [hold("not_identified", format!("the disc is not identified ({})", show(&g(&ident, "kind"))), None, json!({"kind": g(&ident, "kind")}))]})
    } else {
        let mut p = if kind == "movie" { plan_movie(&ident, &files)? } else { plan_series(&ident, &eps, &files)? };
        if conf(&ident, "confidence") < confident() {
            p["hold"].as_array_mut().unwrap().insert(
                0,
                hold(
                    "low_confidence",
                    format!("identity confidence {} below {}", show(&g(&ident, "confidence")), confident()),
                    None,
                    json!({"what": "identity", "confidence": g(&ident, "confidence"), "threshold": confident()}),
                ),
            );
        }
        p["hold"].as_array_mut().unwrap().extend(disagreement_holds(&ident, "identity"));
        p
    };
    let out = config::get().library_out().clone();
    let disc = disc_name(run_dir, &ident, rip);
    let mut described = extra_descriptions(&ident);
    described.extend(extra_descriptions(&eps));
    let index: HashMap<String, String> = files.iter().filter(|f| !g(f, "makemkv_index").is_null()).map(|f| (s(f, "file").to_string(), show(&g(f, "makemkv_index")))).collect();
    name_extras(&mut p, &disc, &described, &index, &|d| out.join(d).exists());
    if p["moves"].as_array().is_some_and(|m| m.iter().any(|mv| s(mv, "what") == "extra")) {
        p["disc_name"] = json!(disc);
    }
    let mut exists = Vec::new();
    for mv in p["moves"].as_array().into_iter().flatten() {
        for dst in destinations(mv) {
            let named = p["hold"].as_array().into_iter().flatten().any(|h| s(h, "kind") == "already_exists" && s(&h["details"], "dst") == dst);
            if !named && out.join(&dst).exists() {
                exists.push(hold("already_exists", format!("{dst} already exists"), mv.get("title"), json!({"dst": dst})));
            }
        }
    }
    p["hold"].as_array_mut().unwrap().extend(exists);
    if let Some(failed) = rip.get("failed").and_then(Value::as_array).filter(|f| !f.is_empty()) {
        let two: Vec<String> = failed.iter().take(2).map(show).collect();
        p["hold"].as_array_mut().unwrap().push(hold("rip_failed", format!("the rip failed on part of the disc: {two:?}"), None, json!({"failed": failed})));
    }
    if let Some(h) = partial_recovery(rip) {
        p["hold"].as_array_mut().unwrap().push(h);
    }
    p["identity"] = json!({"kind": g(&ident, "kind"), "title": g(&ident, "title"), "year": g(&ident, "year"), "tmdb_id": g(&ident, "tmdb_id"), "season": g(&ident, "season"), "confidence": g(&ident, "confidence")});
    if p.get("unlisted").is_some() {
        p["identity"]["unlisted"] = ident["unlisted"].clone();
    }
    Ok(p)
}

/// The `partial_recovery` hold of a rip salvaged from a partial DVD image (rip.json `salvage`, see salvage.rs):
/// how much of each title was recovered.
pub fn partial_recovery(rip: &Value) -> Option<Value> {
    let sv = rip.get("salvage").filter(|v| v.is_object())?;
    let parts: Vec<String> = rip["files"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| {
            let x = &f["salvaged"];
            let of = x["title_length_s"].as_u64().map(|l| format!(" of {l} s")).unwrap_or_default();
            let t = f["title"].as_u64().map(|t| format!("title {t}")).unwrap_or_else(|| format!("title set {}", show(&x["vts"])));
            format!("{} s{of} of {t} ({})", show(&f["length_s"]), Path::new(s(f, "file")).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
        })
        .collect();
    let gb = |v: &Value| v.as_u64().map(|b| format!("{:.2} GB", b as f64 / 1e9)).unwrap_or_else(|| "?".into());
    let unread = format!("{} of {} unread", gb(&sv["unread_bytes"]), gb(&sv["disc_bytes"]));
    let what = if parts.is_empty() { "nothing long enough".to_string() } else { parts.join(", ") };
    Some(hold(
        "partial_recovery",
        format!("MakeMKV could not open the partial image ({unread}); recovered from the part that was read: {what}. Reinsert the disc (in either drive) to read more"),
        None,
        json!({"recovered_s": sv["recovered_s"], "unread_bytes": sv["unread_bytes"], "disc_bytes": sv["disc_bytes"], "why": sv["why"]}),
    ))
}

/// A disc label that names no particular disc: empty, an authoring tool's default (`DVD_VIDEO`, `DVDVolume`,
/// `DVD_2082_E`, `BDMV`) or a bare disc number (`D1`, `DISC_2`), which every disc of a set may carry.
pub fn generic_label(label: &str) -> bool {
    let l = label.trim().to_uppercase().replace([' ', '-'], "_");
    const NAMES: &[&str] = &[
        "DVD_VIDEO", "DVDVIDEO", "DVDVOLUME", "DVD_VOLUME", "DVD", "VIDEO_TS", "BDMV", "BDROM", "BD_ROM", "BLURAY", "BLU_RAY",
        "BD", "DISC", "DISK", "VOLUME", "NO_LABEL", "NO_NAME", "UNTITLED", "CDROM", "UDF_VOLUME", "VIDEO", "MOVIE",
    ];
    let numbered = Regex::new(r"^(DVD|BD|DISC|DISK|D|VOLUME|VOL)_?\d+(_[A-Z])?$").unwrap();
    l.chars().count() < 3 || NAMES.contains(&l.as_str()) || numbered.is_match(&l)
}

/// The name extras of this disc carry: its volume label (run.json from identify, else the capture's
/// summary.json), or the capture folder's name when the label is generic.
fn disc_name(run_dir: &Path, ident: &Value, rip: &Value) -> String {
    let capture = [rip.get("capture"), ident.get("capture")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find(|c| !c.is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            let n = run_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            n.strip_prefix("identify-").unwrap_or(&n).to_string()
        });
    let label = read_json(&run_dir.join("run.json"))
        .and_then(|r| r.get("label").and_then(Value::as_str).map(String::from))
        .filter(|l| !l.trim().is_empty())
        .or_else(|| (!capture.is_empty()).then(|| crate::ops::summary(&capture).get("label").and_then(Value::as_str).map(String::from)).flatten())
        .unwrap_or_default();
    let label = clean(&label);
    if generic_label(&label) && !capture.is_empty() { clean(&capture) } else { label }
}

/// The agent's names for extras (`extras: [{title, name, makemkv_index?}]` in identify.json or episodes.json),
/// keyed by DVD title ("2"), or by title and MakeMKV entry ("2#5") when the agent named one entry of a title
/// MakeMKV lists several times (its PGCs, its angles).
fn extra_descriptions(answer: &Value) -> HashMap<String, String> {
    answer["extras"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let name = clean(s(e, "name"));
            let t = e.get("title").filter(|t| !t.is_null())?;
            let key = match e.get("makemkv_index").filter(|i| !i.is_null()) {
                Some(i) => format!("{}#{}", show(t), show(i)),
                None => show(t),
            };
            (!name.is_empty()).then_some((key, name))
        })
        .collect()
}

/// The agent's name for an extra move: by its MakeMKV entry (`index`: ripped file -> makemkv_index), else by title.
fn description_of<'a>(mv: &Value, described: &'a HashMap<String, String>, index: &HashMap<String, String>) -> Option<&'a String> {
    let t = show(&g(mv, "title"));
    index.get(s(mv, "src")).and_then(|i| described.get(&format!("{t}#{i}"))).or_else(|| described.get(&t))
}

/// Give each extra in a plan a file name of its own, so the discs of a set (whose MakeMKV files are all
/// `<volume>_tNN.mkv`, and a set's volume names are often the same) never collide in one extras folder.
/// An extra the agent described is named by its description; where two descriptions clash (in this plan, or
/// with a file already in the folder) the disc's name is put in front. Any other extra is the disc's name with
/// MakeMKV's `_tNN` suffix. The extras folder (the layout's) is kept.
fn name_extras(p: &mut Value, disc: &str, described: &HashMap<String, String>, index: &HashMap<String, String>, taken: &dyn Fn(&str) -> bool) {
    let Some(moves) = p["moves"].as_array_mut() else { return };
    let tnn = Regex::new(r"(_t\d+)$").unwrap();
    let mut named: Vec<(usize, String, String, bool, String)> = vec![]; // move, folder, name, from a description, _tNN
    for (i, mv) in moves.iter().enumerate() {
        if s(mv, "what") != "extra" {
            continue;
        }
        let dst = s(mv, "dst");
        let folder = dst.rsplit_once('/').map(|(f, _)| f.to_string()).unwrap_or_default();
        let st = stem(s(mv, "src"));
        let suffix = tnn.captures(&st).map(|c| c[1].to_string()).unwrap_or_else(|| format!("_{st}"));
        match description_of(mv, described, index) {
            Some(d) => named.push((i, folder, d.clone(), true, suffix)),
            None => named.push((i, folder, format!("{disc}{suffix}"), false, suffix)),
        }
    }
    let path = |f: &str, n: &str| if f.is_empty() { format!("{n}.mkv") } else { format!("{f}/{n}.mkv") };
    let mut count: HashMap<String, usize> = HashMap::new();
    for (_, f, n, _, _) in &named {
        *count.entry(path(f, n)).or_default() += 1;
    }
    for (i, f, n, from_desc, _) in &mut named {
        if *from_desc && (count[&path(f, n)] > 1 || taken(&path(f, n))) {
            *n = format!("{disc} - {n}");
        }
        if *from_desc && let Some(d) = description_of(&moves[*i], described, index) {
            moves[*i]["description"] = json!(d);
        }
    }
    // The same description twice on one disc: the title number tells them apart, and where one title gave
    // several entries (its parts or angles, named once for the title), MakeMKV's _tNN as well.
    let titled: Vec<String> = named.iter().map(|(_, f, n, _, _)| path(f, n)).collect();
    let mut count: HashMap<String, usize> = HashMap::new();
    for p in &titled {
        *count.entry(p.clone()).or_default() += 1;
    }
    let mut renamed: Vec<String> = vec![];
    for (k, (i, _, n, _, _)) in named.iter().enumerate() {
        renamed.push(if count[&titled[k]] > 1 { format!("{n} (title {})", show(&g(&moves[*i], "title"))) } else { n.clone() });
    }
    let mut count: HashMap<String, usize> = HashMap::new();
    for (k, (_, f, _, _, _)) in named.iter().enumerate() {
        *count.entry(path(f, &renamed[k])).or_default() += 1;
    }
    for (k, (i, f, _, _, suffix)) in named.iter().enumerate() {
        let n = if count[&path(f, &renamed[k])] > 1 { format!("{}{suffix}", renamed[k]) } else { renamed[k].clone() };
        moves[*i]["dst"] = json!(path(f, &n));
    }
}

fn ffmpeg_ok(c: &mut Command) -> anyhow::Result<()> {
    let o = crate::util::run(c, None)?;
    if !o.status.success() {
        anyhow::bail!("{}", crate::util::tail(&crate::util::lossy(&o.stderr), 1500));
    }
    Ok(())
}

/// Cut `src` at the given chapter numbers (1 = first) into `dsts`, stream copy, each keeping its own chapter marks.
pub fn split(src: &Path, chapters: &[i64], dsts: &[PathBuf]) -> anyhow::Result<Vec<Value>> {
    let j = media::probe_file(src)?;
    let chap: Vec<f64> = j["chapters"].as_array().into_iter().flatten().map(|c| num(&c["start_time"]).unwrap_or(0.0)).collect();
    let dur = j.pointer("/format/duration").and_then(num).ok_or_else(|| anyhow::anyhow!("{}: no duration", src.display()))?;
    let mut sorted: Vec<i64> = chapters.to_vec();
    sorted.sort();
    sorted.dedup();
    if chapters.first() != Some(&1) || chapters != sorted.as_slice() || *chapters.last().unwrap() as usize > chap.len() || chapters.len() != dsts.len() {
        anyhow::bail!("bad start chapters {chapters:?} for a file with {} chapters", chap.len());
    }
    let starts: Vec<f64> = chapters.iter().map(|n| chap[*n as usize - 1]).collect();
    let tmp = dsts[0].parent().unwrap().join(".split");
    std::fs::create_dir_all(&tmp)?;
    let times: Vec<String> = starts[1..].iter().map(|s| format!("{s:.3}")).collect();
    ffmpeg_ok(
        Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(src)
            .args(["-map", "0", "-c", "copy", "-f", "segment", "-segment_times", &times.join(","), "-reset_timestamps", "1"])
            .arg(tmp.join("seg%02d.mkv")),
    )?;
    let mut out = Vec::new();
    let meta = tmp.join("meta.txt");
    for (i, (st, dst)) in starts.iter().zip(dsts).enumerate() {
        let end = starts.get(i + 1).copied().unwrap_or(dur);
        let seg = tmp.join(format!("seg{i:02}.mkv"));
        let seg_dur = media::probe_file(&seg)?.pointer("/format/duration").and_then(num).unwrap_or(0.0);
        let mut marks = vec![0.0];
        marks.extend(chap.iter().filter(|c| st + 2.0 < **c && **c < end - 2.0).map(|c| c - st));
        marks.push(seg_dur);
        let mut text = String::from(";FFMETADATA1\n");
        for (k, w) in marks.windows(2).enumerate() {
            text.push_str(&format!(
                "[CHAPTER]\nTIMEBASE=1/1000\nSTART={}\nEND={}\ntitle=Chapter {}\n",
                (w[0] * 1000.0) as i64,
                (w[1] * 1000.0) as i64,
                k + 1
            ));
        }
        std::fs::write(&meta, text)?;
        std::fs::create_dir_all(dst.parent().unwrap())?;
        ffmpeg_ok(
            Command::new("ffmpeg")
                .args(["-v", "error", "-n", "-i"])
                .arg(&seg)
                .arg("-i")
                .arg(&meta)
                .args(["-map", "0", "-map_metadata", "0", "-map_chapters", "1", "-c", "copy"])
                .arg(dst),
        )?;
        std::fs::remove_file(&seg)?;
        out.push(json!({"dst": dst.display().to_string(), "start_s": round(*st, 3), "duration_s": round(seg_dur, 1)}));
    }
    std::fs::remove_file(&meta).ok();
    std::fs::remove_dir(&tmp).ok();
    Ok(out)
}

/// rename(2) with RENAME_NOREPLACE: never replaces an existing `dst`.
fn rename_noreplace(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let a = CString::new(src.as_os_str().as_bytes())?;
    let b = CString::new(dst.as_os_str().as_bytes())?;
    // SAFETY: both are valid NUL-terminated paths.
    let r = unsafe { libc::renameat2(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_NOREPLACE) };
    if r == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// The filesystem cannot rename with RENAME_NOREPLACE (some network and FUSE filesystems), or `src` and `dst`
/// are on different filesystems.
fn no_noreplace(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EINVAL) | Some(libc::ENOSYS) | Some(libc::EOPNOTSUPP))
}

/// Move a file without ever replacing one. On one filesystem: rename(2) with RENAME_NOREPLACE. Across
/// filesystems (paths.staging on another disk than the library: EXDEV), or where the library's filesystem has
/// no RENAME_NOREPLACE: copy_into_place, then the source removed only once the copy is in place.
fn move_noreplace(src: &Path, dst: &Path) -> anyhow::Result<()> {
    match rename_noreplace(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) || no_noreplace(&e) => {
            copy_into_place(src, dst)?;
            std::fs::remove_file(src).with_context(|| format!("{} copied to {}, but not removed", src.display(), dst.display()))?;
            Ok(())
        }
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => anyhow::bail!("{} appeared while filing; stopped", dst.display()),
        Err(e) => Err(anyhow::anyhow!("move {} -> {}: {e}", src.display(), dst.display())),
    }
}

/// The hidden file a cross-filesystem copy is written to before it gets `dst`'s name: `.NAME.partial` beside it.
fn partial_path(dst: &Path) -> PathBuf {
    dst.with_file_name(format!(".{}.partial", dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()))
}

/// Copy `src` to `dst` (which must not exist) so the library never shows a half-written file under its real
/// name: write `.NAME.partial` beside `dst` (one an interrupted copy left is overwritten), sync it, check its
/// size against the source's, give it the source's permissions and modification time, then rename it to `dst`
/// without replacing anything and sync the folder. Any failure removes the partial file; the source is untouched.
fn copy_into_place(src: &Path, dst: &Path) -> anyhow::Result<()> {
    let part = partial_path(dst);
    let r = (|| -> anyhow::Result<()> {
        let meta = std::fs::metadata(src)?;
        let mut from = std::fs::File::open(src)?;
        let mut to = std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(&part)?;
        let n = std::io::copy(&mut from, &mut to)?;
        to.sync_all()?;
        let written = to.metadata()?.len();
        if n != meta.len() || written != meta.len() {
            anyhow::bail!("copy of {} is {written} bytes, the source {} bytes", src.display(), meta.len());
        }
        to.set_permissions(meta.permissions())?;
        if let Ok(t) = meta.modified() {
            to.set_modified(t).ok();
        }
        drop(to);
        place(&part, dst)?;
        if let Some(dir) = dst.parent() {
            std::fs::File::open(dir).and_then(|d| d.sync_all()).ok();
        }
        Ok(())
    })();
    if r.is_err() {
        std::fs::remove_file(&part).ok();
    }
    r.with_context(|| format!("copying {} to {}", src.display(), dst.display()))
}

/// Give `part` the name `dst` on the same filesystem, never replacing a file: RENAME_NOREPLACE, else a hard
/// link then `part` removed, else (no hard links either) a plain rename after checking `dst` is absent.
fn place(part: &Path, dst: &Path) -> anyhow::Result<()> {
    let appeared = || anyhow::anyhow!("{} appeared while filing; stopped", dst.display());
    match rename_noreplace(part, dst) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => Err(appeared()),
        Err(e) if no_noreplace(&e) => match std::fs::hard_link(part, dst) {
            Ok(()) => {
                std::fs::remove_file(part)?;
                Ok(())
            }
            Err(l) if l.kind() == std::io::ErrorKind::AlreadyExists => Err(appeared()),
            Err(_) => {
                if dst.exists() {
                    return Err(appeared());
                }
                Ok(std::fs::rename(part, dst)?)
            }
        },
        Err(e) => Err(e.into()),
    }
}

/// Room filing needs in the library: plain moves from another filesystem are copies (their size), and splits
/// write their parts beside a set of segments (twice the source, at the peak). Moves already made (no source
/// left) and discards need nothing; moves on the library's own filesystem are renames. Err when `out`'s
/// filesystem has less free, so filing stops before it copies anything rather than filling the library's disk.
fn check_library_space(plan: &Value, out: &Path) -> anyhow::Result<()> {
    let out_dev = crate::capture::device_of(out)?;
    let mut need = 0u64;
    for mv in plan["moves"].as_array().into_iter().flatten() {
        let src = PathBuf::from(s(mv, "src"));
        let Ok(m) = std::fs::metadata(&src) else { continue };
        if mv.get("discard").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if mv.get("split_chapters").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
            need += 2 * m.len();
        } else if crate::capture::device_of(&src)? != out_dev {
            need += m.len();
        }
    }
    if need == 0 {
        return Ok(());
    }
    let free = crate::capture::free_bytes(crate::capture::existing(out))?;
    library_space_error(need, free, out)
}

/// Filing keeps this much free in the library beyond what it writes.
const LIBRARY_MARGIN: u64 = 1 << 30;

fn library_space_error(need: u64, free: u64, out: &Path) -> anyhow::Result<()> {
    if free < need + LIBRARY_MARGIN {
        anyhow::bail!(
            "not enough space in the library to file this disc: {} has {:.1} GB free, filing copies {:.1} GB there (+ 1 GB margin); free space there, then file again",
            out.display(),
            free as f64 / 1e9,
            need as f64 / 1e9
        );
    }
    Ok(())
}

/// Carry out a plan with no holds. Moves never overwrite; splits write new files, then remove the source.
/// Returns what was done, one entry per move.
pub fn apply(plan: &Value) -> anyhow::Result<Value> {
    if let Some(h) = plan["hold"].as_array().filter(|h| !h.is_empty()) {
        anyhow::bail!("held: {}", serde_json::to_string(h)?);
    }
    let out = config::get().library_out().clone();
    check_library_space(plan, &out)?;
    let mut done = Vec::new();
    for mv in plan["moves"].as_array().into_iter().flatten() {
        let src = PathBuf::from(s(mv, "src"));
        // Filing resumed after a restart (src/queue.rs): a move made last time has no source left.
        if !src.exists()
            && let Some(d) = already_done(mv, &src, &out)
        {
            done.push(d);
            continue;
        }
        if mv.get("discard").and_then(Value::as_bool) == Some(true) {
            std::fs::remove_file(&src)?;
            done.push(json!({"discarded": src.display().to_string(), "why": g(mv, "what")}));
        } else if let Some(ch) = mv.get("split_chapters").and_then(Value::as_array).filter(|a| !a.is_empty()) {
            let chapters: Vec<i64> = ch.iter().filter_map(num).map(|n| n as i64).collect();
            let dsts: Vec<PathBuf> = destinations(mv).iter().map(|d| out.join(d)).collect();
            if let Some(d) = dsts.iter().find(|d| d.exists()) {
                anyhow::bail!("{} appeared while filing; stopped", d.display());
            }
            let parts = split(&src, &chapters, &dsts)?;
            std::fs::remove_file(&src)?;
            done.push(json!({"split": src.display().to_string(), "into": parts}));
        } else {
            let dst = out.join(s(mv, "dst"));
            std::fs::create_dir_all(dst.parent().unwrap())?;
            if dst.exists() {
                anyhow::bail!("{} appeared while filing; stopped", dst.display());
            }
            let size = std::fs::metadata(&src)?.len();
            move_noreplace(&src, &dst)?;
            done.push(json!({"moved": src.display().to_string(), "to": dst.display().to_string(), "bytes": size}));
        }
    }
    Ok(Value::Array(done))
}

/// A move whose source is gone but whose result is there (all its destinations exist, or it was a discard):
/// what it did, marked `already`. None: not done, so filing fails on the missing source as before.
fn already_done(mv: &Value, src: &Path, out: &Path) -> Option<Value> {
    let s_ = src.display().to_string();
    if mv.get("discard").and_then(Value::as_bool) == Some(true) {
        return Some(json!({"discarded": s_, "why": g(mv, "what"), "already": true}));
    }
    if mv.get("split_chapters").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
        let dsts: Vec<PathBuf> = destinations(mv).iter().map(|d| out.join(d)).collect();
        if !dsts.is_empty() && dsts.iter().all(|d| d.exists()) {
            return Some(json!({"split": s_, "into": dsts.iter().map(|d| d.display().to_string()).collect::<Vec<_>>(), "already": true}));
        }
        return None;
    }
    let dst = out.join(s(mv, "dst"));
    let bytes = std::fs::metadata(&dst).ok()?.len();
    Some(json!({"moved": s_, "to": dst.display().to_string(), "bytes": bytes, "already": true}))
}

/// The rip result for a run folder: its rip.json, else staging/<capture>/rip.json.
pub fn rip_for(run_dir: &Path) -> anyhow::Result<Value> {
    if let Some(r) = read_json(&run_dir.join("rip.json")) {
        return Ok(r);
    }
    let name = run_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let name = name.strip_prefix("identify-").unwrap_or(&name);
    let p = config::get().paths.staging.join(name).join("rip.json");
    read_json(&p).ok_or_else(|| anyhow::anyhow!("no rip.json in {} or {}", run_dir.display(), p.display()))
}

pub fn cli(args: &[String]) -> anyhow::Result<()> {
    let Some(dir) = args.iter().find(|a| !a.starts_with("--")) else {
        anyhow::bail!("usage: disc-ripper file RUN_DIR [--apply]");
    };
    let run_dir = PathBuf::from(dir);
    let rip = rip_for(&run_dir)?;
    let mut p = plan(&run_dir, &rip)?;
    if args.iter().any(|a| a == "--apply") && p["hold"].as_array().is_some_and(|h| h.is_empty()) {
        p["done"] = apply(&p)?;
    }
    let text = serde_json::to_string_pretty(&p)?;
    std::fs::write(run_dir.join("filing.json"), &text)?;
    println!("{text}");
    Ok(())
}

#[cfg(test)]
mod hold_tests {
    use super::*;

    #[test]
    fn salvaged_rip_is_held_with_its_length() {
        let rip = json!({"files": [{"title": 1, "length_s": 4265, "file": "/data/staging/X/salvaged_vts01_1.mkv",
                                    "salvaged": {"vts": 1, "title_length_s": 7068}}],
                         "salvage": {"recovered_s": 4265, "unread_bytes": 1_698_594_816u64, "disc_bytes": 4_335_828_992u64, "why": "MakeMKV listed no titles"}});
        let h = partial_recovery(&rip).unwrap();
        assert_eq!(h["kind"], "partial_recovery");
        let m = h["message"].as_str().unwrap();
        assert!(m.contains("1.70 GB of 4.34 GB unread"), "{m}");
        assert!(m.contains("4265 s of 7068 s of title 1 (salvaged_vts01_1.mkv)"), "{m}");
        assert_eq!(h["details"]["recovered_s"], 4265);
        assert!(partial_recovery(&json!({"files": []})).is_none());
        let none = partial_recovery(&json!({"files": [], "salvage": {"recovered_s": 0}})).unwrap();
        assert!(none["message"].as_str().unwrap().contains("nothing long enough"));
    }

    #[test]
    fn disagreements_become_holds() {
        let eps = json!({"disagreements": [
            {"title": 6, "seen": "title card 'Disaster' at 0:52", "database": "s01e02 'The Challenge'"},
            {"seen": "cover says 1986", "database": "first aired 1985"}
        ]});
        let h = disagreement_holds(&eps, "episode map");
        assert_eq!(h.len(), 2);
        assert_eq!(h[0]["kind"], "database_disagrees");
        assert_eq!(h[0]["title"], 6);
        assert!(h[0]["message"].as_str().unwrap().starts_with("title 6: the disc shows title card 'Disaster'"));
        assert_eq!(h[1]["title"], Value::Null);
        assert!(disagreement_holds(&json!({}), "identity").is_empty());
    }

    #[test]
    fn kinds_and_messages() {
        let p = json!({"hold": [hold("low_confidence", "a", None, json!({})), hold("database_disagrees", "b", Some(&json!(4)), json!({}))]});
        assert_eq!(hold_kinds(&p), vec!["low_confidence", "database_disagrees"]);
        assert_eq!(hold_messages(&p), vec!["a", "b"]);
    }
}

#[cfg(test)]
mod extras_tests {
    use super::*;

    fn plan_of(disc: &str, files: &[(i64, &str)]) -> Value {
        let moves: Vec<Value> = files
            .iter()
            .map(|(t, f)| json!({"src": format!("/staging/{disc}/{f}"), "dst": format!("tv/Show (2008)/extras/{}", Path::new(f).file_name().unwrap().to_string_lossy()), "what": "extra", "title": t}))
            .collect();
        json!({"kind": "series", "moves": moves, "hold": []})
    }

    fn dsts(p: &Value) -> Vec<String> {
        p["moves"].as_array().unwrap().iter().map(|m| s(m, "dst").to_string()).collect()
    }

    #[test]
    fn generic_labels() {
        for l in ["", "DVD_VIDEO", "DVDVolume", "DVD_2082_E", "BDMV", "D1", "DISC_2", "dvd video"] {
            assert!(generic_label(l), "{l}");
        }
        for l in ["STARWARS_CLONE_WARS_S2_DISC_3", "PRINCESS_BRIDE_CE", "BAND_OF_BROTHERS_D4"] {
            assert!(!generic_label(l), "{l}");
        }
    }

    #[test]
    fn extras_named_per_makemkv_entry() {
        // Die Another Day disc 2: title 2 is MakeMKV's entries 0-7 (seven featurettes, then their play-all).
        let mut p = plan_of("DAD2", &[(2, "D_t00.mkv"), (2, "D_t01.mkv"), (2, "D_t07.mkv"), (9, "D_t28.mkv"), (5, "D_t12.mkv"), (5, "D_t13.mkv")]);
        let ident = json!({"extras": [
            {"title": 2, "makemkv_index": 0, "name": "Inside Die Another Day - Part 1"},
            {"title": 2, "makemkv_index": 1, "name": "Inside Die Another Day - Part 2"},
            {"title": 2, "makemkv_index": 7, "name": "Inside Die Another Day - Play All"},
            {"title": 9, "name": "Title Design"},
            {"title": 5, "name": "Storyboard"}]});
        let index: HashMap<String, String> = [("D_t00", 0), ("D_t01", 1), ("D_t07", 7), ("D_t28", 28), ("D_t12", 12), ("D_t13", 13)]
            .iter()
            .map(|(f, i)| (format!("/staging/DAD2/{f}.mkv"), i.to_string()))
            .collect();
        name_extras(&mut p, "DIE_ANOTHER_DAY_DISC2", &extra_descriptions(&ident), &index, &|_| false);
        assert_eq!(
            dsts(&p),
            [
                "tv/Show (2008)/extras/Inside Die Another Day - Part 1.mkv",
                "tv/Show (2008)/extras/Inside Die Another Day - Part 2.mkv",
                "tv/Show (2008)/extras/Inside Die Another Day - Play All.mkv",
                "tv/Show (2008)/extras/Title Design.mkv",
                // One name for a title of two angles: the disc's name, then the title, then MakeMKV's _tNN apart.
                "tv/Show (2008)/extras/DIE_ANOTHER_DAY_DISC2 - Storyboard (title 5)_t12.mkv",
                "tv/Show (2008)/extras/DIE_ANOTHER_DAY_DISC2 - Storyboard (title 5)_t13.mkv",
            ]
        );
        assert_eq!(s(&p["moves"][2], "description"), "Inside Die Another Day - Play All");
    }

    #[test]
    fn two_discs_of_a_set_get_distinct_extras() {
        // Every disc of the set has volume name D1, so MakeMKV writes D1_t07.mkv on both.
        let none = HashMap::new();
        let mut a = plan_of("S2D3", &[(9, "D1_t07.mkv")]);
        let mut b = plan_of("S2D4", &[(9, "D1_t07.mkv")]);
        name_extras(&mut a, "STARWARS_CLONE_WARS_S2_DISC_3", &none, &HashMap::new(), &|_| false);
        name_extras(&mut b, "STARWARS_CLONE_WARS_S2_DISC_4", &none, &HashMap::new(), &|_| false);
        assert_eq!(dsts(&a), ["tv/Show (2008)/extras/STARWARS_CLONE_WARS_S2_DISC_3_t07.mkv"]);
        assert_eq!(dsts(&b), ["tv/Show (2008)/extras/STARWARS_CLONE_WARS_S2_DISC_4_t07.mkv"]);
        assert_ne!(dsts(&a), dsts(&b));
    }

    #[test]
    fn descriptions_name_extras_and_clashes_get_the_disc() {
        let d: HashMap<String, String> = [("9".to_string(), "Trailer".to_string()), ("10".to_string(), "Making Of".to_string())].into();
        let mut p = plan_of("X", &[(9, "D1_t07.mkv"), (10, "D1_t08.mkv"), (11, "D1_t09.mkv")]);
        // A Trailer.mkv from another disc of the set is already in the folder.
        name_extras(&mut p, "SHOW_DISC_2", &d, &HashMap::new(), &|x| x == "tv/Show (2008)/extras/Trailer.mkv");
        assert_eq!(
            dsts(&p),
            ["tv/Show (2008)/extras/SHOW_DISC_2 - Trailer.mkv", "tv/Show (2008)/extras/Making Of.mkv", "tv/Show (2008)/extras/SHOW_DISC_2_t09.mkv"]
        );
        assert_eq!(p["moves"][1]["description"], "Making Of");
        // The same description twice on one disc.
        let d: HashMap<String, String> = [("1".to_string(), "Trailer".to_string()), ("2".to_string(), "Trailer".to_string())].into();
        let mut p = plan_of("X", &[(1, "a_t00.mkv"), (2, "a_t01.mkv")]);
        name_extras(&mut p, "FILM", &d, &HashMap::new(), &|_| false);
        assert_eq!(dsts(&p), ["tv/Show (2008)/extras/FILM - Trailer (title 1).mkv", "tv/Show (2008)/extras/FILM - Trailer (title 2).mkv"]);
    }

    #[test]
    fn disc_name_falls_back_to_the_capture() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("run.json"), r#"{"label": "D1"}"#).unwrap();
        let rip = json!({"capture": "CLONE_WARS-20261219-0105"});
        assert_eq!(disc_name(d.path(), &json!({}), &rip), "CLONE_WARS-20261219-0105");
        std::fs::write(d.path().join("run.json"), r#"{"label": "STARWARS_CLONE_WARS_S2_DISC_3"}"#).unwrap();
        assert_eq!(disc_name(d.path(), &json!({}), &rip), "STARWARS_CLONE_WARS_S2_DISC_3");
    }

    /// Filing resumed after a restart: a move already made is skipped, one not made is not.
    #[test]
    fn already_made_moves_are_recognised() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path();
        std::fs::create_dir_all(out.join("movies/F (2000)")).unwrap();
        std::fs::write(out.join("movies/F (2000)/F (2000).mkv"), b"abc").unwrap();
        let src = out.join("staging/X/t00.mkv");
        let mv = json!({"src": src.display().to_string(), "dst": "movies/F (2000)/F (2000).mkv", "what": "main"});
        let r = already_done(&mv, &src, out).unwrap();
        assert_eq!((r["already"].clone(), r["bytes"].clone()), (json!(true), json!(3)));
        let missing = json!({"src": src.display().to_string(), "dst": "movies/G (2001)/G (2001).mkv", "what": "main"});
        assert!(already_done(&missing, &src, out).is_none());
        assert!(already_done(&json!({"src": "x", "discard": true, "what": "duplicate"}), &src, out).is_some());
    }

    #[test]
    fn agent_descriptions_by_title() {
        let e = extra_descriptions(&json!({"extras": [{"title": 9, "name": "Behind: the Scenes"}, {"title": 3, "name": ""}]}));
        assert_eq!(e.len(), 1);
        assert_eq!(e["9"], "Behind - the Scenes");
    }
}

#[cfg(test)]
mod move_tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dr-move-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&d).ok();
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn copy_into_place_keeps_source_until_placed_and_leaves_no_partial() {
        let d = tmp("copy");
        let src = d.join("a.mkv");
        std::fs::write(&src, vec![7u8; 300_000]).unwrap();
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o640)).unwrap();
        let dst = d.join("lib/Movie (1987).mkv");
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        // a partial file an interrupted copy left is overwritten
        std::fs::write(partial_path(&dst), b"stale").unwrap();
        copy_into_place(&src, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), vec![7u8; 300_000]);
        assert!(src.exists());
        assert!(!partial_path(&dst).exists());
        let (a, b) = (std::fs::metadata(&src).unwrap(), std::fs::metadata(&dst).unwrap());
        assert_eq!(b.permissions().mode() & 0o777, 0o640);
        assert_eq!(a.mtime(), b.mtime());
        // never over an existing file: the copy is dropped, both files stay as they were
        std::fs::write(&src, b"other").unwrap();
        let e = copy_into_place(&src, &dst).unwrap_err();
        assert!(format!("{e:#}").contains("appeared while filing"), "{e:#}");
        assert_eq!(std::fs::metadata(&dst).unwrap().len(), 300_000);
        assert!(!partial_path(&dst).exists());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn move_across_filesystems() {
        // /dev/shm is a tmpfs: a move from there to the temp dir is a copy (EXDEV), when the two differ
        let shm = Path::new("/dev/shm");
        let d = tmp("xdev");
        if !shm.is_dir() || std::fs::metadata(shm).unwrap().dev() == std::fs::metadata(&d).unwrap().dev() {
            return;
        }
        let src = shm.join(format!("dr-move-{}.mkv", std::process::id()));
        std::fs::write(&src, b"title bytes").unwrap();
        let dst = d.join("x.mkv");
        move_noreplace(&src, &dst).unwrap();
        assert!(!src.exists());
        assert_eq!(std::fs::read(&dst).unwrap(), b"title bytes");
        assert!(!partial_path(&dst).exists());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn library_space() {
        let out = Path::new("/lib");
        assert!(library_space_error(10 << 30, 12 << 30, out).is_ok());
        let e = library_space_error(10 << 30, 10 << 30, out).unwrap_err().to_string();
        assert!(e.contains("not enough space in the library") && e.contains("/lib"), "{e}");
        // nothing to copy: moves on the library's own filesystem, gone sources and discards need no space
        let d = tmp("space");
        std::fs::write(d.join("a.mkv"), b"x").unwrap();
        let plan = json!({"moves": [
            {"src": d.join("a.mkv").display().to_string(), "dst": "movies/A.mkv"},
            {"src": d.join("gone.mkv").display().to_string(), "dst": "movies/B.mkv"},
        ]});
        assert!(check_library_space(&plan, &d.join("library")).is_ok());
        std::fs::remove_dir_all(&d).ok();
    }
}

#[cfg(test)]
mod bonus_disc_tests {
    use super::*;

    fn f(title: i64, file: &str, len: f64) -> Value {
        json!({"title": title, "file": format!("/staging/D/{file}"), "length_s": len})
    }

    fn whats(moves: &[Value]) -> Vec<(String, String)> {
        moves.iter().map(|m| (s(m, "what").to_string(), s(m, "dst").to_string())).collect()
    }

    const DST: &str = "movies/Inception (2010)/Inception (2010).mkv";
    const FOLDER: &str = "movies/Inception (2010)";

    /// INCEPTION-20261219-2004: the special-features Blu-ray, one 1.28 GB title, the film (148 min) in the library.
    #[test]
    fn extras_disc_of_a_filed_film_goes_to_its_extras() {
        let files = [f(0, "Inception- Special Features_t00.mkv", 2700.0)];
        let have = Some(("movies/Inception (2010) {tmdb-27205}", true));
        let (folder, moves, holds) = movie_moves(&files, 148.0 * 60.0, false, false, FOLDER, DST, "Inception", have);
        assert!(holds.is_empty(), "{holds:?}");
        assert_eq!(folder, "movies/Inception (2010) {tmdb-27205}");
        assert_eq!(whats(&moves), [("extra".into(), "movies/Inception (2010) {tmdb-27205}/extras/Inception- Special Features_t00.mkv".into())]);
    }

    #[test]
    fn extras_disc_of_a_film_not_in_the_library_files_no_main_feature() {
        let files = [f(0, "B_t00.mkv", 1500.0), f(1, "B_t01.mkv", 2400.0)];
        let (folder, moves, holds) = movie_moves(&files, 100.0 * 60.0, false, false, FOLDER, DST, "Inception", None);
        assert!(holds.is_empty());
        assert_eq!(folder, FOLDER);
        assert!(moves.iter().all(|m| s(m, "what") == "extra" && s(m, "dst").starts_with("movies/Inception (2010)/extras/")), "{moves:?}");
    }

    /// dr-3mq: INCEPTION-20261219-2004 again, the film a loose file at the section root (pre-existing naming, not
    /// the movie pattern): no parallel "Inception (2010)" folder; the extras are planned for a folder named as the
    /// file is, and the disc is held `film_not_in_folder` with the one move that makes that folder the film's.
    #[test]
    fn extras_disc_of_a_loose_film_is_held_with_the_move() {
        let files = [f(0, "INCEPTION_t00.mkv", 688.0), f(1, "INCEPTION_t01.mkv", 3543.0)];
        let have = "movies/Inception {2010} {imdb-tt1375666}.mkv";
        let (folder, moves, holds) = movie_moves(&files, 148.0 * 60.0, false, false, FOLDER, DST, "Inception", Some((have, false)));
        assert_eq!(folder, "movies/Inception {2010} {imdb-tt1375666}");
        assert!(moves.iter().all(|m| s(m, "what") == "extra" && s(m, "dst").starts_with("movies/Inception {2010} {imdb-tt1375666}/extras/")), "{moves:?}");
        assert_eq!(hold_kinds(&json!({"hold": holds})), ["film_not_in_folder"]);
        let d = &holds[0]["details"];
        assert_eq!(s(d, "existing"), have);
        assert_eq!(s(&d["move"], "dst"), "movies/Inception {2010} {imdb-tt1375666}/Inception {2010} {imdb-tt1375666}.mkv");
        assert!(s(&holds[0], "message").contains("needs your yes"), "{holds:?}");
        // The film disc itself, the film loose: still `already_exists` only.
        let files = [f(0, "A_t00.mkv", 8880.0)];
        let (_, _, holds) = movie_moves(&files, 148.0 * 60.0, false, false, FOLDER, DST, "Inception", Some((have, false)));
        assert_eq!(hold_kinds(&json!({"hold": holds})), ["already_exists"]);
    }

    /// INCEPTION-20261219-1836: the film disc, the film already filed: held as before.
    #[test]
    fn film_disc_of_a_filed_film_is_still_held() {
        let files = [f(0, "A_t00.mkv", 8880.0), f(1, "A_t01.mkv", 120.0)];
        let (_, moves, holds) = movie_moves(&files, 148.0 * 60.0, false, false, FOLDER, DST, "Inception", Some((FOLDER, true)));
        assert_eq!(hold_kinds(&json!({"hold": holds})), ["already_exists"]);
        assert_eq!(whats(&moves)[0], ("main feature".into(), DST.into()));
        assert_eq!(s(&moves[0], "src"), "/staging/D/A_t00.mkv");
    }

    /// DIE_ANOTHER_DAY_DISC2-20261221-2148 as MakeMKV lists it (title 2 = seven featurettes and their play-all,
    /// titles 3-15 shorter), the film (133 min) in the library as a folder. Production held it `already_exists`
    /// with title 2's play-all as the main feature.
    fn die_another_day_d2() -> Vec<Value> {
        let mut files: Vec<Value> = [688.0, 545.0, 527.0, 389.0, 481.0, 798.0, 1465.0, 4893.0].iter().enumerate().map(|(i, l)| f(2, &format!("D_t{i:02}.mkv"), *l)).collect();
        files.extend([(3, 263.0), (9, 598.0), (11, 173.0), (15, 71.0)].iter().enumerate().map(|(k, (t, l))| f(*t, &format!("D_t{:02}.mkv", 8 + k), *l)));
        files
    }

    #[test]
    fn a_play_all_of_one_titles_parts_is_not_the_film() {
        let files = die_another_day_d2();
        assert!(play_all_of_parts(&files, 7));
        assert!((0..files.len()).filter(|&i| i != 7).all(|i| !play_all_of_parts(&files, i)));
        assert_eq!(feature_title(&files, 133.0 * 60.0), None);
        let have = Some(("movies/Die Another Day (2002)", true));
        let (folder, moves, holds) = movie_moves(&files, 133.0 * 60.0, false, false, FOLDER, DST, "Die Another Day", have);
        assert!(holds.is_empty(), "{holds:?}");
        assert_eq!(folder, "movies/Die Another Day (2002)");
        assert!(moves.iter().all(|m| s(m, "what") == "extra"));
        // A film whose title is one long PGC and whose extras are another title is untouched.
        let film = [f(1, "A_t00.mkv", 7980.0), f(2, "A_t01.mkv", 600.0), f(2, "A_t02.mkv", 700.0)];
        assert_eq!(feature_title(&film, 133.0 * 60.0), Some(0));
    }

    #[test]
    fn extras_only_answer_files_no_main_feature() {
        // The identifier read the menus: a bonus disc, though one title is film-length (a long documentary).
        let files = [f(1, "B_t00.mkv", 7200.0), f(2, "B_t01.mkv", 600.0)];
        let (_, moves, holds) = movie_moves(&files, 133.0 * 60.0, false, true, FOLDER, DST, "Die Another Day", Some((FOLDER, true)));
        assert!(holds.is_empty(), "{holds:?}");
        assert!(moves.iter().all(|m| s(m, "what") == "extra"));
        let (_, moves, _) = movie_moves(&files, 133.0 * 60.0, false, false, FOLDER, DST, "Die Another Day", None);
        assert_eq!(s(&moves[0], "what"), "main feature");
    }

    #[test]
    fn unreadable_main_feature_is_held_not_ripped() {
        let files = [f(0, "A_t00.mkv", 600.0)];
        let (_, moves, holds) = movie_moves(&files, 148.0 * 60.0, true, false, FOLDER, DST, "Inception", None);
        assert_eq!(hold_kinds(&json!({"hold": holds})), ["not_ripped"]);
        assert!(moves.iter().all(|m| s(m, "what") == "extra"));
    }

    #[test]
    fn no_runtime_takes_the_longest_as_the_film() {
        let files = [f(0, "A_t00.mkv", 600.0), f(1, "A_t01.mkv", 5400.0)];
        assert_eq!(feature_title(&files, 0.0), Some(1));
        assert_eq!(feature_title(&files, 6000.0), Some(1));
        assert_eq!(feature_title(&files, 10000.0), None);
    }
}

#[cfg(test)]
mod unlisted_tests {
    use super::*;

    fn fixture(name: &str) -> (Value, Vec<Value>) {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unlisted").join(format!("{name}.json"));
        let j: Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        (j["identify"].clone(), j["rip"]["files"].as_array().unwrap().clone())
    }

    const BRAHMS: &str = "PD_BRAHMS-20261220-1710";
    const YOGA: &str = "0561519_FLOW_YOGA_FOR_BEGINNERS-20261220-0722";

    fn plan_on(ident: &Value, files: &[Value], root: &Path, section: &str, threshold: f64) -> Value {
        let mut l = crate::config::Library::default().layout();
        l.sections.push(layout::Section { path: "other".into(), role: "other".into(), note: String::new() });
        let c = Unlisted { file: true, threshold, section, layout: &l, root, kids_split: true, extras_folder: "extras" };
        plan_unlisted(ident, files, &c).unwrap()
    }

    fn moves(p: &Value) -> Vec<(String, String)> {
        p["moves"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (show(&g(m, "title")), if m.get("discard").is_some() { format!("discard: {}", s(m, "what")) } else { s(m, "dst").to_string() }))
            .collect()
    }

    #[test]
    fn fixtures_are_unlisted_answers() {
        for n in [BRAHMS, YOGA] {
            assert!(unlisted_answer(&fixture(n).0), "{n}");
        }
        assert!(!unlisted_answer(&json!({"kind": "unknown", "title": "X", "unlisted": {}})));
        assert!(!unlisted_answer(&json!({"kind": "movie", "title": "X"})));
    }

    /// Off (the default): held not_on_tmdb, the hold naming the agent's title; nothing moved.
    #[test]
    fn off_by_default_holds_naming_the_title() {
        assert!(!crate::config::Identify::default().file_unlisted);
        let d = tempfile::tempdir().unwrap();
        let (ident, files) = fixture(BRAHMS);
        std::fs::write(d.path().join("identify.json"), ident.to_string()).unwrap();
        let p = plan(d.path(), &json!({"files": files})).unwrap();
        assert_eq!(hold_kinds(&p), ["not_on_tmdb"]);
        assert!(p["moves"].as_array().unwrap().is_empty());
        let m = &hold_messages(&p)[0];
        assert!(m.contains("Let's Have a Playdate with Brahms (2007)") && m.contains("file_unlisted is off"), "{m}");
        assert_eq!(p["hold"][0]["details"]["suggested"], "Let's Have a Playdate with Brahms (2007)");
        assert_eq!(p["unlisted"], true);
        assert_eq!(p["identity"]["unlisted"]["kids"], true);
        // A movie answer with neither id nor `unlisted` is still not_identified.
        let mut bare = ident.clone();
        bare.as_object_mut().unwrap().remove("unlisted");
        std::fs::write(d.path().join("identify.json"), bare.to_string()).unwrap();
        assert_eq!(hold_kinds(&plan(d.path(), &json!({"files": files})).unwrap()), ["not_identified"]);
    }

    /// On: one program, kids -> kids_movies; title 2 (same streams as title 1) discarded; title 5 (other audio) an extra.
    #[test]
    fn brahms_files_one_program_into_kids_movies() {
        let d = tempfile::tempdir().unwrap();
        let (ident, files) = fixture(BRAHMS);
        let p = plan_on(&ident, &files, d.path(), "", 0.8);
        assert!(p["hold"].as_array().unwrap().is_empty(), "{}", p["hold"]);
        assert_eq!(p["folder"], "kids_movies/Let's Have a Playdate with Brahms (2007)");
        assert_eq!(
            moves(&p),
            [
                ("1".into(), "kids_movies/Let's Have a Playdate with Brahms (2007)/Let's Have a Playdate with Brahms (2007).mkv".into()),
                ("2".into(), "discard: duplicate of title 1".into()),
                ("5".into(), "kids_movies/Let's Have a Playdate with Brahms (2007)/extras/B3_t02.mkv".into()),
            ]
        );
        // Below the threshold: held low_confidence (the reviewer's to clear), the plan otherwise the same.
        let mut unsure = ident.clone();
        unsure["confidence"] = json!(0.7);
        let p = plan_on(&unsure, &files, d.path(), "", 0.8);
        assert_eq!(hold_kinds(&p), ["low_confidence"]);
        // A user-picked section (role other).
        let p = plan_on(&ident, &files, d.path(), "other", 0.8);
        assert_eq!(p["folder"], "other/Let's Have a Playdate with Brahms (2007)");
        // Already in the library: held.
        std::fs::create_dir_all(d.path().join("kids_movies/Let's Have a Playdate with Brahms (2007)")).unwrap();
        std::fs::write(d.path().join("kids_movies/Let's Have a Playdate with Brahms (2007)/Let's Have a Playdate with Brahms (2007).mkv"), b"x").unwrap();
        assert_eq!(hold_kinds(&plan_on(&ident, &files, d.path(), "", 0.8)), ["already_exists"]);
    }

    /// On: four practices, not kids -> movies, one folder, "<Title> - <part>" each.
    #[test]
    fn flow_yoga_files_four_parts_in_one_folder() {
        let d = tempfile::tempdir().unwrap();
        let (ident, files) = fixture(YOGA);
        let p = plan_on(&ident, &files, d.path(), "", 0.8);
        assert!(p["hold"].as_array().unwrap().is_empty(), "{}", p["hold"]);
        let f = "movies/Flow Yoga for Beginners (2015)";
        assert_eq!(
            moves(&p),
            [
                ("2".into(), format!("{f}/Flow Yoga for Beginners - Ready & Go Flow.mkv")),
                ("3".into(), format!("{f}/Flow Yoga for Beginners - Energy Flow.mkv")),
                ("6".into(), format!("{f}/Flow Yoga for Beginners - Empowered Flow.mkv")),
                ("7".into(), format!("{f}/Flow Yoga for Beginners - Focus Flow.mkv")),
            ]
        );
        assert!(p["moves"].as_array().unwrap().iter().all(|m| s(m, "what") == "part"));
        // A part the rip lacks is held.
        let p = plan_on(&ident, &files[..3], d.path(), "", 0.8);
        assert_eq!(hold_kinds(&p), ["not_ripped"]);
    }

    #[test]
    fn unlisted_series_is_held() {
        let d = tempfile::tempdir().unwrap();
        let (mut ident, files) = fixture(YOGA);
        ident["kind"] = json!("series");
        let p = plan_on(&ident, &files, d.path(), "", 0.8);
        assert_eq!(hold_kinds(&p), ["not_on_tmdb"]);
        assert!(hold_messages(&p)[0].contains("series"));
    }

    #[test]
    fn same_program_needs_length_and_size() {
        let f = |t: i64, len: f64, bytes: u64| json!({"title": t, "file": format!("/nonexistent/t{t}.mkv"), "length_s": len, "bytes": bytes});
        assert!(same_program(&f(1, 1277.0, 1229623451), &f(2, 1278.0, 1229623225)));
        assert!(!same_program(&f(1, 1277.0, 1229623451), &f(5, 1278.0, 1226326796)));
        assert!(!same_program(&f(1, 1277.0, 1229623451), &f(2, 1290.0, 1229623451)));
        assert!(!same_program(&f(1, 1277.0, 0), &f(2, 1277.0, 0)));
    }
}
