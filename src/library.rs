//! The media library: listing, show folders, episode order. (owner: ops worker)

use crate::config;
use crate::ops;
use crate::tmdb::{self, g, group_type, s};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::OnceLock;

/// A name reduced to lowercase letters and digits, for comparing titles across spellings.
pub fn norm(t: &str) -> String {
    t.to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect()
}

/// An episode file name: "Show (Year) - s01e02[-e03][ - Title].mkv".
pub fn ep_file_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r" - s(\d+)e(\d+)(?:-e\d+)?(?: - (.+))?\.[A-Za-z0-9]+$").unwrap())
}

pub(crate) fn sorted_dir(d: &Path) -> Vec<std::path::PathBuf> {
    let mut v: Vec<_> = std::fs::read_dir(d).map(|r| r.filter_map(|e| e.ok().map(|e| e.path())).collect()).unwrap_or_default();
    v.sort();
    v
}

/// library_list: folders in a section, optionally only those whose name contains `match` (case-insensitive).
pub fn list(a: &Value) -> anyhow::Result<Value> {
    let section = a.get("section").and_then(Value::as_str).unwrap_or("");
    let sec = ops::resolve_in(section, &config::get().library.layout().paths())?;
    let m = a.get("match").and_then(Value::as_str).unwrap_or("").to_lowercase();
    let mut names: Vec<String> = sorted_dir(&sec)
        .into_iter()
        .filter(|p| p.is_dir())
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .filter(|n| n.to_lowercase().contains(&m))
        .collect();
    names.sort();
    let count = names.len();
    names.truncate(400);
    Ok(json!({"section": section, "count": count, "folders": names}))
}


fn walk_files(d: &Path, out: &mut Vec<std::path::PathBuf>) {
    for p in sorted_dir(d) {
        let Ok(md) = std::fs::symlink_metadata(&p) else { continue };
        if md.is_dir() {
            walk_files(&p, out);
        } else {
            out.push(p);
        }
    }
}

type Key = (i64, i64);

/// library_order: which TMDb numbering the library already uses for a show (its episode files compared, by number
/// and title, with the aired order and each episode group), so a new disc continues it.
pub fn order(a: &Value) -> anyhow::Result<Value> {
    let cfg = config::get();
    let sid = tmdb::int_arg(a, "id")?;
    let name = match a.get("show").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        Some(n) => n.to_string(),
        None => s(&tmdb::get(&format!("tv/{sid}"), &[])?, "name").to_string(),
    };
    let key = norm(&name);
    // The library as it was when this disc was imaged: files filed since (its own, on a rerun) don't count.
    let cutoff: Option<i64> = a
        .get("capture")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .and_then(|c| {
            let base = Path::new(c).file_name()?.to_string_lossy().into_owned();
            let d: Value = serde_json::from_str(&std::fs::read_to_string(cfg.paths.images.join(base).join("disc.json")).ok()?).ok()?;
            chrono::DateTime::parse_from_rfc3339(d.get("started")?.as_str()?).ok().map(|t| t.timestamp())
        });
    struct F {
        folder: String,
        season: i64,
        episode: i64,
        title: String,
    }
    let mut files: Vec<F> = Vec::new();
    let layout = cfg.library.layout();
    for (rel, dn) in crate::layout::show_dirs(&layout, &cfg.paths.library) {
        let d = cfg.paths.library.join(&rel);
        {
            if key.is_empty() || !norm(&dn).contains(&key) {
                continue;
            }
            let mut all = Vec::new();
            walk_files(&d, &mut all);
            for p in all {
                if p.to_string_lossy().contains(&format!("/{}/", crate::config::get().library.extras_folder)) {
                    continue;
                }
                let fname = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                // " - s01e02 - Title" (our default naming) gives the title too; other namings the numbers only.
                let (season, episode, title) = match ep_file_re().captures(&fname) {
                    Some(m) => (m[1].parse().unwrap_or(0), m[2].parse().unwrap_or(0), m.get(3).map(|x| x.as_str().to_string()).unwrap_or_default()),
                    None => match episodes_in_name(&fname) {
                        Some((s, e, _)) => (s, e, String::new()),
                        None => continue,
                    },
                };
                if let (Some(c), Ok(md)) = (cutoff, std::fs::metadata(&p))
                    && md.ctime() >= c {
                    continue; // ctime: when it was filed (a rename sets it)
                }
                files.push(F { folder: rel.clone(), season, episode, title });
            }
        }
    }
    if files.is_empty() {
        let secs: Vec<String> = layout.tv_paths().iter().map(|s| format!("{s}/")).collect();
        return Ok(json!({"show": name, "in_library": false, "note": format!("No episodes of this show in {}: number in the order the disc follows (aired unless the disc is not one consecutive run in it).", secs.join(" or "))}));
    }
    let mut have: BTreeMap<Key, String> = BTreeMap::new();
    for f in &files {
        have.insert((f.season, f.episode), f.title.clone());
    }
    struct Order {
        order: String,
        group: Value,
        map: BTreeMap<Key, Value>,
        matched: usize,
    }
    let mut orders = Vec::new();
    let mut aired = BTreeMap::new();
    for season in have.keys().map(|k| k.0).collect::<BTreeSet<_>>() {
        if let Ok(r) = tmdb::get(&format!("tv/{sid}/season/{season}"), &[]) {
            for e in r.get("episodes").and_then(Value::as_array).into_iter().flatten() {
                if let Some(n) = e.get("episode_number").and_then(Value::as_i64) {
                    aired.insert((season, n), g(e, "name"));
                }
            }
        }
    }
    orders.push(Order { order: "aired (TMDb default)".into(), group: Value::Null, map: aired, matched: 0 });
    let groups = tmdb::get(&format!("tv/{sid}/episode_groups"), &[]).ok();
    for gr in groups.as_ref().and_then(|r| r.get("results")).and_then(Value::as_array).into_iter().flatten() {
        let Ok(gd) = tmdb::get(&format!("tv/episode_group/{}", tmdb::show(&g(gr, "id"))), &[]) else { continue };
        let mut m = BTreeMap::new();
        for part in gd.get("groups").and_then(Value::as_array).into_iter().flatten() {
            let po = part.get("order").and_then(Value::as_i64).unwrap_or(-1);
            for (i, x) in tmdb::sorted_by_order(part.get("episodes")).iter().enumerate() {
                m.insert((po, i as i64 + 1), g(x, "name"));
            }
        }
        orders.push(Order {
            order: format!("{} ({} order)", tmdb::show(&g(gr, "name")), tmdb::show(&group_type(&g(gr, "type")))),
            group: g(gr, "id"),
            map: m,
            matched: 0,
        });
    }
    let titled: Vec<Key> = have.iter().filter(|(_, t)| !t.is_empty()).map(|(k, _)| *k).collect();
    for o in orders.iter_mut() {
        o.matched = titled.iter().filter(|k| norm(o.map.get(k).and_then(Value::as_str).unwrap_or("")) == norm(&have[k])).count();
    }
    // Most titles matched; on a tie the aired order (Python's max keeps the first of equal keys).
    let mut best = &orders[0];
    for o in &orders[1..] {
        if (o.matched, o.group.is_null()) > (best.matched, best.group.is_null()) {
            best = o;
        }
    }
    let mut by_season: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for (se, ep) in have.keys() {
        by_season.entry(*se).or_default().push(*ep);
    }
    let last = *have.keys().next_back().unwrap();
    let nxt = best.map.iter().find(|(k, v)| **k > last && v.as_str().is_some_and(|s| !s.is_empty()));
    let folders: BTreeSet<&str> = files.iter().map(|f| f.folder.as_str()).collect();
    let lib_eps: serde_json::Map<String, Value> = by_season.iter().map(|(se, eps)| (format!("season {se}"), json!(eps))).collect();
    Ok(json!({
        "show": name, "in_library": true, "folders": folders,
        "library_episodes": lib_eps,
        "orders": orders.iter().map(|o| json!({"order": o.order, "group": o.group, "titles_matched": o.matched, "of": titled.len()})).collect::<Vec<_>>(),
        "library_order": {"order": best.order, "group": best.group},
        "next_after_library": nxt.map(|((se, ep), t)| json!({"season": se, "episode": ep, "title": t})),
        "note": "Number this disc in `library_order` (pass its `group` to tmdb_season, if any), continuing the library's seasons: a disc that continues the show usually starts at `next_after_library`.",
    }))
}

/// What a library folder's (or a flat file's) name says: "The Princess Bride (1987) {tmdb-2493}",
/// "Spirited Away (2001) [tmdbid-129]", "Blade Runner (1982) {edition-Final Cut}".
#[derive(Debug, Default, PartialEq)]
pub struct EntryName {
    /// The title through `norm`, without year, ID tags or bracketed media info.
    pub title: String,
    pub year: Option<i64>,
    pub tmdb: Option<i64>,
    pub tvdb: Option<i64>,
    /// "tt0093779".
    pub imdb: Option<String>,
    pub edition: Option<String>,
}

/// Parse a folder or file stem as the servers name films and shows (Plex `{tmdb-N}`, Jellyfin `[tmdbid-N]`, Kodi
/// `{tmdb=N}`, `{edition-X}`, Radarr's `[Bluray-1080p]`-style suffixes and `-GROUP`).
pub fn parse_entry(name: &str) -> EntryName {
    static TAG: OnceLock<Regex> = OnceLock::new();
    static YEAR: OnceLock<Regex> = OnceLock::new();
    let tag = TAG.get_or_init(|| Regex::new(r"[\{\[]([^\}\]]*)[\}\]]").unwrap());
    let idk = Regex::new(r"(?i)^\s*(tmdb|tmdbid|tvdb|tvdbid|imdb|imdbid|edition)\s*[-=]\s*(.+?)\s*$").unwrap();
    let mut e = EntryName::default();
    for c in tag.captures_iter(name) {
        if let Some(m) = idk.captures(&c[1]) {
            let v = m[2].to_string();
            match m[1].to_lowercase().as_str() {
                "tmdb" | "tmdbid" => e.tmdb = v.parse().ok(),
                "tvdb" | "tvdbid" => e.tvdb = v.parse().ok(),
                "imdb" | "imdbid" => e.imdb = Some(v.to_lowercase()),
                _ => e.edition = Some(v),
            }
        }
    }
    // The title and year come first; tags, media info and a Jellyfin " - Final Cut" version follow the year,
    // which some libraries write in braces ("Akira {1988} {imdb-tt0094625}").
    let head = tag.find(name).map(|m| &name[..m.start()]).unwrap_or(name);
    match YEAR.get_or_init(|| Regex::new(r"\((\d{4})\)").unwrap()).captures_iter(head).last() {
        Some(m) => {
            e.year = m[1].parse().ok();
            e.title = norm(&head[..m.get(0).unwrap().start()]);
        }
        None => {
            e.title = norm(head);
            e.year = tag.captures(name).filter(|c| c[0].starts_with('{') && c[1].len() == 4).and_then(|c| c[1].parse().ok());
        }
    }
    e
}

const VIDEO_EXT: &[&str] = &["mkv", "mp4", "m4v", "avi", "ts", "m2ts", "iso", "mov", "wmv", "mpg", "mpeg", "webm", "vob"];

pub(crate) fn is_video(p: &Path) -> bool {
    p.is_file() && p.extension().and_then(|x| x.to_str()).is_some_and(|x| VIDEO_EXT.contains(&x.to_lowercase().as_str()))
}

/// The film being filed: its title, year and database ids.
#[derive(Debug, Default, Clone)]
pub struct Film<'a> {
    pub title: &'a str,
    pub year: Option<i64>,
    pub tmdb: Option<i64>,
    pub imdb: Option<&'a str>,
}

fn same_film(c: &EntryName, f: &Film) -> bool {
    if c.edition.is_some() {
        return false; // another edition (Plex keeps each in its own folder): a different entry
    }
    if let (Some(a), Some(b)) = (c.tmdb, f.tmdb) {
        return a == b;
    }
    if let (Some(a), Some(b)) = (&c.imdb, f.imdb.filter(|i| !i.is_empty())) {
        return a.eq_ignore_ascii_case(b);
    }
    let (title, year) = (f.title, f.year);
    !c.title.is_empty() && c.title == norm(title) && match (c.year, year) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// The film already in one section (a directory: `movies`, `kids_movies`, a mergerfs pool path), whatever its
/// files are called: a folder whose name gives the same TMDb or IMDb id, or the same title and year, holding a video file
/// or a BDMV/VIDEO_TS folder; or, in a flat section, a video file so named. Other sections do not count (the
/// same film in movies and movies-4k is normal), nor folders of another edition. A folder of the film is preferred
/// to a loose file of it, so a bonus disc's extras go where the film's folder already is.
pub fn film_in_section(section: &Path, film: &Film) -> Option<std::path::PathBuf> {
    let mut loose = None;
    for p in sorted_dir(section) {
        if p.is_dir() {
            let n = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if !same_film(&parse_entry(&n), film) {
                continue;
            }
            let has = sorted_dir(&p).iter().any(|q| {
                is_video(q) || (q.is_dir() && q.file_name().is_some_and(|n| n == "BDMV" || n == "VIDEO_TS"))
            });
            if has {
                return Some(p);
            }
        } else if is_video(&p) {
            let n = p.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if loose.is_none() && same_film(&parse_entry(&n), film) {
                loose = Some(p);
            }
        }
    }
    loose
}

/// The season a folder of a show is for: "Season 02", "Season 2", "S02", "Specials" (0).
fn season_of(dir: &str) -> Option<i64> {
    if dir.eq_ignore_ascii_case("specials") {
        return Some(0);
    }
    let re = Regex::new(r"(?i)^(?:season|series|s)\s*0*(\d+)$").unwrap();
    re.captures(dir.trim()).and_then(|m| m[1].parse().ok())
}

/// The episodes a file name covers: "… - S02E01 - …", "s01e01-e02", "S01E01E02", "1x03".
pub fn episodes_in_name(name: &str) -> Option<(i64, i64, i64)> {
    static SE: OnceLock<Regex> = OnceLock::new();
    static X: OnceLock<Regex> = OnceLock::new();
    let se = SE.get_or_init(|| Regex::new(r"(?i)(?:^|[^a-z0-9])s(\d{1,4})e(\d{1,4})((?:-?e\d{1,4})*)").unwrap());
    let x = X.get_or_init(|| Regex::new(r"(?i)(?:^|[^a-z0-9])(\d{1,2})x(\d{2,3})((?:-\d{1,2}x\d{2,3})*)(?:[^a-z0-9]|$)").unwrap());
    let last = |rest: &str, first: i64| {
        Regex::new(r"(\d+)\D*$").unwrap().captures(rest).and_then(|m| m[1].parse().ok()).unwrap_or(first)
    };
    if let Some(m) = se.captures(name).or_else(|| x.captures(name)) {
        let (s, e): (i64, i64) = (m[1].parse().ok()?, m[2].parse().ok()?);
        return Some((s, e, last(&m[3], e)));
    }
    None
}

/// The file of this episode already in a show's folder, whatever it is called (Sonarr adds quality and release
/// group): a video file in the season's folder, or directly in the show folder, whose name covers the episode.
pub fn episode_in_show(show: &Path, season: i64, episode: i64) -> Option<std::path::PathBuf> {
    let mut dirs = vec![show.to_path_buf()];
    dirs.extend(sorted_dir(show).into_iter().filter(|p| p.is_dir() && p.file_name().and_then(|n| n.to_str()).and_then(season_of) == Some(season)));
    for d in dirs {
        for p in sorted_dir(&d) {
            let n = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if is_video(&p) && episodes_in_name(&n).is_some_and(|(s, a, b)| s == season && a <= episode && episode <= b) {
                return Some(p);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn entry_names() {
        let e = parse_entry("The Princess Bride (1987) {tmdb-2493} [Bluray-1080p][DTS-HD MA 5.1][x264]-GRP");
        assert_eq!((e.title.as_str(), e.year, e.tmdb, e.edition), ("theprincessbride", Some(1987), Some(2493), None));
        let e = parse_entry("Spirited Away (2001) [tmdbid-129]");
        assert_eq!((e.title.as_str(), e.year, e.tmdb), ("spiritedaway", Some(2001), Some(129)));
        assert_eq!(parse_entry("Paddington (2014) {tmdb=116149}").tmdb, Some(116149));
        assert_eq!(parse_entry("Mad Men (2007) {tvdb-80337}").tvdb, Some(80337));
        assert_eq!(parse_entry("Mad Men (2007) {tvdb-80337}").title, "madmen");
        assert_eq!(parse_entry("The Office (US) (2005)").title, "theofficeus");
        assert_eq!(parse_entry("Blade Runner (1982) {edition-Final Cut}").edition.as_deref(), Some("Final Cut"));
        let e = parse_entry("Blade Runner (1982) - Final Cut");
        assert_eq!((e.title.as_str(), e.year), ("bladerunner", Some(1982)));
        assert_eq!(parse_entry("Amelie").year, None);
        // Flat files with the year in braces and an IMDb tag (the deployed library's older entries).
        let e = parse_entry("Akira {1988} {imdb-tt0094625}");
        assert_eq!((e.title.as_str(), e.year, e.imdb.as_deref()), ("akira", Some(1988), Some("tt0094625")));
        assert_eq!(parse_entry("X2: X-Men United").title, "x2xmenunited");
    }

    #[test]
    fn episode_names() {
        assert_eq!(episodes_in_name("Mad Men (2007) - S02E01 - For Those [Bluray-1080p]-GRP.mkv"), Some((2, 1, 1)));
        assert_eq!(episodes_in_name("Band of Brothers (2001) - S01E01-E02 - Currahee.mkv"), Some((1, 1, 2)));
        assert_eq!(episodes_in_name("show - s01e03e04.mkv"), Some((1, 3, 4)));
        assert_eq!(episodes_in_name("Show 1x03.mkv"), Some((1, 3, 3)));
        assert_eq!(episodes_in_name("The Daily Show (1996) - 2024-03-04 - Guest.ts"), None);
        assert_eq!(episodes_in_name("Seasons.mkv"), None);
    }

    fn fis(sec: &Path, title: &str, year: Option<i64>, tmdb: Option<i64>) -> Option<PathBuf> {
        film_in_section(sec, &Film { title, year, tmdb, imdb: None })
    }

    fn s<'a>(v: &'a toml::Value, k: &str) -> &'a str {
        v.get(k).and_then(|x| x.as_str()).unwrap_or("")
    }

    /// A fixture's tree as files under `root`, with a mergerfs pool's branches also shown at the pool path.
    fn build(dir: &Path, root: &Path) -> toml::Value {
        let layout: toml::Value = toml::from_str(&fs::read_to_string(dir.join("layout.toml")).unwrap()).unwrap();
        let tree: Vec<String> = fs::read_to_string(dir.join("tree.txt")).unwrap().lines().map(String::from).collect();
        let mut vis = tree.clone();
        if let Some(pool) = layout.get("pool") {
            let p = s(pool, "path").trim_end_matches('/');
            for b in pool["branches"].as_array().unwrap() {
                let b = b.as_str().unwrap();
                vis.extend(tree.iter().filter_map(|l| l.strip_prefix(b)).filter(|r| r.starts_with('/')).map(|r| format!("{p}{r}")));
            }
        }
        for l in vis {
            let p = root.join(&l[1..]);
            if l.ends_with('/') {
                fs::create_dir_all(&p).unwrap();
            } else {
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(&p, b"").unwrap();
            }
        }
        layout
    }

    /// Every layout's known answer: `hold = "already_exists"` exactly where the film's folder (or the episode) is
    /// in the target section, under whatever name; never because of another section.
    #[test]
    fn already_exists_on_library_fixtures() {
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/libraries");
        let mut n = 0;
        let mut held = Vec::new();
        for e in fs::read_dir(&fx).unwrap() {
            let dir = e.unwrap().path();
            let name = dir.file_name().unwrap().to_string_lossy().into_owned();
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let layout = build(&dir, root);
            let secs = layout["sections"].as_array().unwrap();
            for x in layout["expect"].as_array().unwrap() {
                let main = s(x, "main");
                let sv = secs.iter().find(|v| main.starts_with(&format!("{}/", s(v, "path").trim_end_matches('/')))).unwrap();
                let sec = s(sv, "path").trim_end_matches('/');
                let depth = 1 + usize::from(sv.get("subfolders").is_some());
                let parts: Vec<&str> = main[sec.len() + 1..].split('/').collect();
                let want = s(x, "hold") == "already_exists";
                let found: Option<PathBuf> = if s(x, "kind") == "movie" {
                    // The film's entry (its folder, or the file in a flat section) and the directory holding it.
                    let item = parts[..depth.min(parts.len())].join("/");
                    let at = root.join(&sec[1..]).join(&item);
                    let stem = if parts.len() > depth { item.rsplit('/').next().unwrap().to_string() } else { at.file_stem().unwrap().to_string_lossy().into_owned() };
                    let en = parse_entry(&stem);
                    let tmdb = x.get("tmdb").and_then(|v| v.as_integer());
                    // Without the folder's own title: the TMDb id alone where the folder has one, else title and year.
                    let title = Regex::new(r"\s*[\(\{\[].*$").unwrap().replace(&stem, "").to_string();
                    assert_eq!(norm(&title), en.title, "{name}: {stem}");
                    fis(at.parent().unwrap(), &title, en.year, tmdb)
                } else {
                    let show = root.join(&sec[1..]).join(parts[0]);
                    episode_in_show(&show, x["season"].as_integer().unwrap(), x["episode"].as_integer().unwrap())
                };
                assert_eq!(found.is_some(), want, "{name}: {main}: found {found:?}");
                if want {
                    held.push(name.clone());
                }
                n += 1;
            }
        }
        held.sort();
        assert_eq!(held, ["mergerfs-multidisk", "trash-unraid-plex"]);
        assert!(n >= 16, "{n} expectations");
    }

    #[test]
    fn same_film_in_other_sections_does_not_count() {
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/libraries");
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        build(&fx.join("plex-many-libraries"), root);
        let m = root.join("srv/media");
        // Spirited Away is in movies-4k and kids-movies, not movies.
        assert_eq!(fis(&m.join("movies"), "Spirited Away", Some(2001), Some(129)), None);
        assert!(fis(&m.join("movies-4k"), "Spirited Away", Some(2001), Some(129)).is_some());
        assert!(fis(&m.join("kids-movies"), "Spirited Away", Some(2001), None).is_some());
        // Another year is another film; a folder holding only extras is not the film.
        assert_eq!(fis(&m.join("movies"), "Blade Runner", Some(2017), None), None);
        fs::create_dir_all(m.join("movies/Amelie (2001)/Trailers")).unwrap();
        fs::remove_file(m.join("movies/Amelie (2001)/Amelie (2001).mkv")).unwrap();
        assert_eq!(fis(&m.join("movies"), "Amelie", Some(2001), None), None);

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        build(&fx.join("trash-unraid-plex"), root);
        let mv = root.join("mnt/user/data/media/movies");
        // The TMDb id decides when the folder carries one, whatever the title's spelling.
        assert!(fis(&mv, "La Princesa Prometida", Some(1987), Some(2493)).is_some());
        assert_eq!(fis(&mv, "The Princess Bride", Some(1987), Some(1)), None);
        // An edition folder is another entry; Radarr's in-file edition is the plain folder's film.
        assert!(fis(&mv, "Blade Runner", Some(1982), Some(78)).is_some());
        let show = root.join("mnt/user/data/media/tv/Mad Men (2007) {tvdb-80337}");
        assert!(episode_in_show(&show, 1, 2).is_some());
        assert_eq!(episode_in_show(&show, 2, 1), None);
        let bob = root.join("mnt/user/data/media/tv/Band of Brothers (2001) {tvdb-74205}");
        assert!(episode_in_show(&bob, 1, 2).is_some());
        assert_eq!(episode_in_show(&bob, 1, 3), None);
    }

    #[test]
    fn flat_files_with_imdb_tags() {
        let tmp = tempfile::tempdir().unwrap();
        let m = tmp.path().join("movies");
        fs::create_dir_all(&m).unwrap();
        for f in ["Crash {2004} {imdb-tt0375679}.mkv", "Akira {1988} {imdb-tt0094625}.mkv", "Elf (2003)/Elf (2003).mkv"] {
            fs::create_dir_all(m.join(f).parent().unwrap()).unwrap();
            fs::write(m.join(f), b"").unwrap();
        }
        assert!(fis(&m, "Akira", Some(1988), Some(149)).is_some());
        assert!(fis(&m, "Elf", Some(2003), Some(10719)).is_some());
        // Cronenberg's Crash (1996) is not Haggis's (2004): the year, and the IMDb id where TMDb gives one.
        assert_eq!(fis(&m, "Crash", Some(1996), None), None);
        assert_eq!(film_in_section(&m, &Film { title: "Crash", year: Some(2004), tmdb: Some(1), imdb: Some("tt0115964") }), None);
        assert!(film_in_section(&m, &Film { title: "Crash", year: None, tmdb: None, imdb: Some("tt0375679") }).is_some());
    }

    /// dr-3mq: the film both loose and in a folder of its own: the folder (where its extras belong); a folder of
    /// it holding no video (only extras) is not the film.
    #[test]
    fn folder_of_the_film_before_a_loose_file() {
        let tmp = tempfile::tempdir().unwrap();
        let m = tmp.path().join("movies");
        let film = Film { title: "Inception", year: Some(2010), tmdb: Some(27205), imdb: Some("tt1375666") };
        for f in ["Inception {2010} {imdb-tt1375666}.mkv", "Inception (2010)/extras/INCEPTION_t00.mkv"] {
            fs::create_dir_all(m.join(f).parent().unwrap()).unwrap();
            fs::write(m.join(f), b"").unwrap();
        }
        assert_eq!(film_in_section(&m, &film), Some(m.join("Inception {2010} {imdb-tt1375666}.mkv")));
        fs::create_dir_all(m.join("Inception {2010} {imdb-tt1375666}")).unwrap();
        fs::write(m.join("Inception {2010} {imdb-tt1375666}/Inception.mkv"), b"").unwrap();
        assert_eq!(film_in_section(&m, &film), Some(m.join("Inception {2010} {imdb-tt1375666}")));
    }
}
