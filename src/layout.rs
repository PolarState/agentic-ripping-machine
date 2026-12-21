//! The library's layout: sections with roles, and the naming patterns filing follows. (owner: ops worker)
//!
//!   disc-ripper library setup [--describe TEXT]   an agent (prompts/librarian.md) explores the library, or reads
//!                                                 TEXT, and proposes a layout; written once you confirm it
//!   disc-ripper library setup --accept FILE       write a proposal (proposal.toml in the setup's run folder)
//!   disc-ripper library show                      the layout in use, checked against the library's files
//!
//! A pattern names a film or an episode, folders and file, without the extension:
//!
//!   {title}< ({year})>/{title}< ({year})>                      films (the default)
//!   {show}< ({show_year})>/Season {season:02}/{show_folder} - s{season:02}e{episode:02}< - {episode_title}>
//!
//! `{name}` is a value, `{name:02}` a number padded to two digits; `<...>` is left out when a value in it is
//! empty; `{{` and `}}` are literal braces (Plex: `{{tmdb-{tmdb}}}`). Films: title, year, tmdb, imdb, genre (the
//! first TMDb genre with a folder in the section, else the first). Episodes: show, show_year, tmdb, tvdb, imdb,
//! genre, season, episode, episode_title, show_folder (the show's folder name: the one already in the library,
//! else the pattern's). An episode pattern's first part naming the show is the show folder; parts before it are
//! grouping folders (a genre). A one-part film pattern is a flat section (the film's file beside the others).

use crate::config;
use crate::library;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::{Component, Path, PathBuf};

pub const DEFAULT_MOVIE: &str = "{title}< ({year})>/{title}< ({year})>";
pub const DEFAULT_EPISODE: &str = "{show}< ({show_year})>/Season {season:02}/{show_folder} - s{season:02}e{episode:02}< - {episode_title}>";

/// movies, kids_movies, tv, kids_tv: filing targets (the first section of each role); other: listed, never filed into.
pub const ROLES: [&str; 5] = ["movies", "kids_movies", "tv", "kids_tv", "other"];
pub const MOVIE_VARS: &[&str] = &["title", "year", "tmdb", "imdb", "genre"];
pub const EPISODE_VARS: &[&str] = &["show", "show_year", "tmdb", "tvdb", "imdb", "genre", "season", "episode", "episode_title", "show_folder"];
const NUMERIC: &[&str] = &["year", "show_year", "tmdb", "tvdb", "season", "episode"];

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Default)]
pub struct Section {
    /// Relative to the library folder; may be nested ("Movies/Kids").
    pub path: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Layout {
    pub sections: Vec<Section>,
    pub movie_pattern: String,
    pub episode_pattern: String,
    pub extras_folder: String,
}

impl Layout {
    /// The section a role files into: the first with that role.
    pub fn target(&self, role: &str) -> Option<&str> {
        self.sections.iter().find(|s| s.role == role).map(|s| s.path.as_str())
    }

    pub fn paths(&self) -> Vec<String> {
        self.sections.iter().map(|s| s.path.clone()).collect()
    }

    /// Every section holding TV (tv, kids_tv), where a show's folder is looked for.
    pub fn tv_paths(&self) -> Vec<String> {
        self.sections.iter().filter(|s| s.role == "tv" || s.role == "kids_tv").map(|s| s.path.clone()).collect()
    }
}

// ---- patterns ----

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Lit(String),
    Var(String, usize),
    Opt(Vec<Tok>),
}

/// One part of a pattern (between slashes) as tokens.
fn parse_part(p: &str) -> anyhow::Result<Vec<Tok>> {
    let mut out: Vec<Tok> = Vec::new();
    let mut opt: Option<Vec<Tok>> = None;
    let mut cs = p.chars().peekable();
    let push = |t: Tok, out: &mut Vec<Tok>, opt: &mut Option<Vec<Tok>>| match opt {
        Some(o) => o.push(t),
        None => out.push(t),
    };
    while let Some(c) = cs.next() {
        match c {
            '{' if cs.peek() == Some(&'{') => {
                cs.next();
                push(Tok::Lit("{".into()), &mut out, &mut opt);
            }
            '}' if cs.peek() == Some(&'}') => {
                cs.next();
                push(Tok::Lit("}".into()), &mut out, &mut opt);
            }
            '{' => {
                let mut inner = String::new();
                loop {
                    match cs.next() {
                        Some('}') => break,
                        Some(x) => inner.push(x),
                        None => anyhow::bail!("{p:?}: an unclosed {{"),
                    }
                }
                let (name, fmt) = inner.split_once(':').unwrap_or((&inner, ""));
                let width = if fmt.is_empty() {
                    0
                } else if fmt.chars().all(|c| c == '0') {
                    fmt.len()
                } else {
                    fmt.trim_start_matches('0').parse().map_err(|_| anyhow::anyhow!("{p:?}: bad format {fmt:?} (use :02)"))?
                };
                anyhow::ensure!(!name.trim().is_empty(), "{p:?}: an empty {{}}");
                push(Tok::Var(name.trim().to_string(), width), &mut out, &mut opt);
            }
            '}' => anyhow::bail!("{p:?}: a lone }} (write }}}} for a literal brace)"),
            '<' => {
                anyhow::ensure!(opt.is_none(), "{p:?}: <...> cannot nest");
                opt = Some(Vec::new());
            }
            '>' => {
                let o = opt.take().ok_or_else(|| anyhow::anyhow!("{p:?}: a > without <"))?;
                out.push(Tok::Opt(o));
            }
            _ => push(Tok::Lit(c.to_string()), &mut out, &mut opt),
        }
    }
    anyhow::ensure!(opt.is_none(), "{p:?}: an unclosed <");
    Ok(out)
}

/// A pattern's parts, each parsed.
fn parse(p: &str) -> anyhow::Result<Vec<Vec<Tok>>> {
    anyhow::ensure!(!p.trim().is_empty(), "an empty pattern");
    p.split('/').map(parse_part).collect()
}

fn var_names(toks: &[Tok], out: &mut Vec<String>) {
    for t in toks {
        match t {
            Tok::Var(n, _) => out.push(n.clone()),
            Tok::Opt(o) => var_names(o, out),
            Tok::Lit(_) => {}
        }
    }
}

/// The values a pattern is filled with; text values are cleaned for file names by the caller ([`clean_value`]).
pub type Vars = BTreeMap<String, String>;

/// A value as part of a file name: colons become " - ", characters no file system takes are dropped.
pub fn clean_value(v: &str) -> String {
    let colon = Regex::new(r"\s*:\s*").unwrap();
    colon.replace_all(v, " - ").chars().filter(|c| !r#"\/*?"<>|"#.contains(*c)).collect()
}

fn render_toks(toks: &[Tok], vars: &Vars) -> Option<String> {
    let mut s = String::new();
    for t in toks {
        match t {
            Tok::Lit(l) => s.push_str(l),
            Tok::Var(n, w) => {
                let v = vars.get(n).map(String::as_str).unwrap_or("");
                if v.is_empty() {
                    return None;
                }
                match (w, v.parse::<i64>()) {
                    (w, Ok(x)) if *w > 0 => s.push_str(&format!("{x:0w$}", w = *w)),
                    _ => s.push_str(v),
                }
            }
            Tok::Opt(o) => s.push_str(&render_toks(o, vars).unwrap_or_default()),
        }
    }
    Some(s)
}

/// Fill one part. An empty value outside <...> is left empty, and what it leaves behind goes too: empty
/// brackets, an ID tag without its id ("{tmdb-}", "[tvdbid-]"), a separator at either end, doubled spaces. The
/// part is trimmed of spaces and dots.
fn render_part(toks: &[Tok], vars: &Vars) -> String {
    let empty = |n: &String| vars.get(n).is_none_or(|v| v.is_empty());
    let gaps = toks.iter().any(|t| matches!(t, Tok::Var(n, _) if empty(n)));
    let filled: Vec<Tok> = toks
        .iter()
        .map(|t| match t {
            Tok::Var(n, _) if empty(n) => Tok::Lit(String::new()),
            t => t.clone(),
        })
        .collect();
    let mut s = render_toks(&filled, vars).unwrap_or_default();
    if gaps {
        for (re, to) in [
            (r"(?i)[\{\[](?:tmdb|tvdb|imdb)(?:id)?[-=][\}\]]", ""),
            (r"\(\s*\)|\[\s*\]|\{\s*\}", ""),
            (r"\s{2,}", " "),
            (r"(?:\s+-)+\s+-\s", " - "),
            (r"^[\s\-_.]+|[\s\-_]+$", ""),
        ] {
            s = Regex::new(re).unwrap().replace_all(&s, to).into_owned();
        }
    }
    s.trim_matches(|c| c == ' ' || c == '.').to_string()
}

/// A pattern filled in: its parts, empty ones left out.
pub fn render(pattern: &str, vars: &Vars) -> anyhow::Result<Vec<String>> {
    Ok(parse(pattern)?.iter().map(|p| render_part(p, vars)).filter(|p| !p.is_empty()).collect())
}

fn regex_toks(toks: &[Tok], out: &mut String) {
    for t in toks {
        match t {
            Tok::Lit(l) => out.push_str(&regex::escape(l)),
            Tok::Var(n, _) if n == "year" || n == "show_year" => out.push_str(r"\d{4}"),
            Tok::Var(n, w) if *w > 0 || NUMERIC.contains(&n.as_str()) => out.push_str(r"\d+"),
            Tok::Var(..) => out.push_str(r"[^/]+?"),
            Tok::Opt(o) => {
                out.push_str("(?:");
                regex_toks(o, out);
                out.push_str(")?");
            }
        }
    }
}

/// A regex matching what the pattern names (a path without extension), to check it against real files.
pub fn matcher(pattern: &str) -> anyhow::Result<Regex> {
    matcher_with(pattern, "")
}

/// The same, also taking a version, part or quality suffix after the name (" - Final Cut", "-cd1", "-E02",
/// " [Bluray-1080p][DTS 5.1]-GRP"): the same entry in the library's naming.
pub fn matcher_suffixed(pattern: &str) -> anyhow::Result<Regex> {
    matcher_with(pattern, r"(?:\s*-.*|\s*\[.*)?")
}

fn matcher_with(pattern: &str, tail: &str) -> anyhow::Result<Regex> {
    let parts = parse(pattern)?;
    let mut r = String::from("^");
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            r.push('/');
        }
        regex_toks(p, &mut r);
    }
    r.push_str(tail);
    r.push('$');
    Ok(Regex::new(&r)?)
}

/// Which part of an episode pattern is the show's folder: the first naming the show.
fn show_index(parts: &[Vec<Tok>]) -> usize {
    parts
        .iter()
        .position(|p| {
            let mut n = vec![];
            var_names(p, &mut n);
            n.iter().any(|v| v == "show" || v == "show_folder")
        })
        .unwrap_or(0)
}

/// What is wrong with a pattern, as messages (none: usable).
pub fn pattern_problems(kind: &str, pattern: &str) -> Vec<String> {
    let parts = match parse(pattern) {
        Ok(p) => p,
        Err(e) => return vec![format!("{kind} pattern: {e}")],
    };
    let mut names = vec![];
    for p in &parts {
        var_names(p, &mut names);
    }
    let known = if kind == "movie" { MOVIE_VARS } else { EPISODE_VARS };
    let mut out: Vec<String> = names
        .iter()
        .filter(|n| !known.contains(&n.as_str()))
        .map(|n| format!("{kind} pattern: unknown value {{{n}}} (known: {})", known.join(", ")))
        .collect();
    let need: &[&str] = if kind == "movie" { &["title"] } else { &["season", "episode"] };
    for n in need {
        if !names.iter().any(|x| x == n) {
            out.push(format!("{kind} pattern: needs {{{n}}}"));
        }
    }
    if kind == "episode" {
        let i = show_index(&parts);
        let mut first = vec![];
        var_names(&parts[i], &mut first);
        if !first.iter().any(|v| v == "show" || v == "show_folder") || i + 1 >= parts.len() {
            out.push("episode pattern: needs a show folder naming {show} before the file".into());
        }
    }
    if parts.iter().any(|p| p.is_empty()) {
        out.push(format!("{kind} pattern: an empty folder (two slashes, or one at an end)"));
    }
    out
}

// ---- where a film or an episode goes ----

/// Where a film is filed, library-relative: `folder` (its folder, extras go inside), `dst` (the main file),
/// `lookup` (the folder whose entries are compared to find the film already filed).
#[derive(Debug, Clone, PartialEq)]
pub struct Dest {
    pub section: String,
    pub folder: String,
    pub dst: String,
    pub lookup: String,
}

fn join(a: &str, parts: &[String]) -> String {
    std::iter::once(a.trim_end_matches('/').to_string()).chain(parts.iter().cloned()).filter(|x| !x.is_empty()).collect::<Vec<_>>().join("/")
}

fn child_dirs(d: &Path) -> Vec<String> {
    library::sorted_dir(d).into_iter().filter(|p| p.is_dir()).filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).collect()
}

/// `{genre}`: the first of the film's genres with a folder in `dir`, else the first.
pub fn pick_genre(dir: &Path, genres: &[String]) -> String {
    let have = child_dirs(dir);
    genres
        .iter()
        .find_map(|g| have.iter().find(|h| h.eq_ignore_ascii_case(g)).cloned())
        .or_else(|| genres.first().cloned())
        .unwrap_or_default()
}

/// The film's destination. `kids`: the kids_movies section if there is one.
pub fn movie_dest(l: &Layout, root: &Path, kids: bool, vars: &Vars, genres: &[String]) -> anyhow::Result<Dest> {
    let section = (if kids { l.target("kids_movies") } else { None })
        .or(l.target("movies"))
        .ok_or_else(|| anyhow::anyhow!("no section with role movies in library.sections"))?
        .to_string();
    movie_dest_in(l, root, section, vars, genres)
}

/// A film's destination in a given section (any role), by the movie pattern.
pub fn movie_dest_in(l: &Layout, root: &Path, section: String, vars: &Vars, genres: &[String]) -> anyhow::Result<Dest> {
    let mut v = vars.clone();
    if l.movie_pattern.contains("{genre") {
        v.insert("genre".into(), clean_value(&pick_genre(&root.join(&section), genres)));
    }
    let parts = render(&l.movie_pattern, &v)?;
    anyhow::ensure!(!parts.is_empty(), "the movie pattern gave an empty name");
    let n = parts.len();
    let dst = format!("{}.mkv", join(&section, &parts));
    Ok(if n == 1 {
        // A flat section: the film's file among the others; a folder of its name only if it has extras.
        Dest { folder: join(&section, &parts), dst, lookup: section.clone(), section }
    } else {
        Dest { folder: join(&section, &parts[..n - 1]), dst, lookup: join(&section, &parts[..n - 2]), section }
    })
}

/// Folders that could be a show's, in the TV sections: (library-relative path, name). At the pattern's depth
/// (grouping folders such as a genre in between).
pub fn show_dirs(l: &Layout, root: &Path) -> Vec<(String, String)> {
    let depth = parse(&l.episode_pattern).map(|p| show_index(&p)).unwrap_or(0);
    let mut out = vec![];
    for sec in l.tv_paths() {
        let mut level = vec![sec.clone()];
        for _ in 0..depth {
            level = level.iter().flat_map(|d| child_dirs(&root.join(d)).into_iter().map(move |c| format!("{d}/{c}"))).collect();
        }
        for d in level {
            for c in child_dirs(&root.join(&d)) {
                out.push((format!("{d}/{c}"), c));
            }
        }
    }
    out
}

/// The show's folder already in the library ("tv/Mad Men (2007)"), matched on the name without its year and ID
/// tags.
pub fn existing_show(l: &Layout, root: &Path, show: &str) -> Option<String> {
    let key = library::norm(show);
    if key.is_empty() {
        return None;
    }
    show_dirs(l, root).into_iter().find(|(_, n)| library::parse_entry(n).title == key).map(|(p, _)| p)
}

/// The show's folder, library-relative: the one already in the library, else a new one in the kids_tv (if
/// `kids` and there is one) or tv section.
pub fn show_folder(l: &Layout, root: &Path, kids: bool, vars: &Vars, genres: &[String]) -> anyhow::Result<String> {
    if let Some(f) = existing_show(l, root, vars.get("show").map(String::as_str).unwrap_or("")) {
        return Ok(f);
    }
    let section = (if kids { l.target("kids_tv") } else { None })
        .or(l.target("tv"))
        .ok_or_else(|| anyhow::anyhow!("no section with role tv in library.sections"))?
        .to_string();
    let parts = parse(&l.episode_pattern)?;
    let i = show_index(&parts);
    let mut v = vars.clone();
    if l.episode_pattern.contains("{genre") {
        v.insert("genre".into(), clean_value(&pick_genre(&root.join(&section), genres)));
    }
    let names: Vec<String> = parts[..=i].iter().map(|p| render_part(p, &v)).filter(|p| !p.is_empty()).collect();
    anyhow::ensure!(!names.is_empty(), "the episode pattern gave an empty show folder");
    Ok(join(&section, &names))
}

/// An episode's file in the show's folder, library-relative, with `.mkv`.
pub fn episode_dst(l: &Layout, show_folder: &str, vars: &Vars) -> anyhow::Result<String> {
    let parts = parse(&l.episode_pattern)?;
    let i = show_index(&parts);
    let mut v = vars.clone();
    v.insert("show_folder".into(), show_folder.rsplit('/').next().unwrap_or("").to_string());
    let rest: Vec<String> = parts[i + 1..].iter().map(|p| render_part(p, &v)).filter(|p| !p.is_empty()).collect();
    anyhow::ensure!(!rest.is_empty(), "the episode pattern gave an empty file name");
    Ok(format!("{}.mkv", join(show_folder, &rest)))
}

// ---- checking a layout against the library ----

/// Extras folders the servers know (Plex's eight, Jellyfin's, Kodi's), compared case-insensitively.
const EXTRAS_DIRS: &[&str] = &[
    "behind the scenes", "deleted scenes", "featurettes", "interviews", "scenes", "shorts", "trailers", "other", "extras",
    "clips", "samples", "backdrops", "theme-music", "specials", "bdmv", "video_ts", "audio_ts", "certificate",
];
const EXTRA_SUFFIXES: &[&str] = &["-trailer", "-behindthescenes", "-deleted", "-deletedscene", "-featurette", "-interview", "-scene", "-short", "-other", "-clip", "-sample", "-extra", ".trailer", "-theme"];

fn is_extra(rel: &str, extras: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    let (dirs, file) = parts.split_at(parts.len() - 1);
    let f = file[0].to_lowercase();
    dirs.iter().any(|d| EXTRAS_DIRS.contains(&d.to_lowercase().as_str()) || d.eq_ignore_ascii_case(extras))
        || EXTRA_SUFFIXES.iter().any(|s| f.contains(s))
        || f == "sample"
}

fn walk(d: &Path, base: &Path, depth: usize, out: &mut Vec<String>, cap: usize) {
    for p in library::sorted_dir(d) {
        if out.len() >= cap {
            return;
        }
        let Ok(md) = std::fs::symlink_metadata(&p) else { continue };
        if md.is_dir() && depth > 0 {
            walk(&p, base, depth - 1, out, cap);
        } else if md.is_file() && library::is_video(&p) {
            let rel = p.strip_prefix(base).unwrap_or(&p).with_extension("");
            out.push(rel.to_string_lossy().into_owned());
        }
    }
}

/// A section path that stays inside the library: relative, no `..`.
fn inside(p: &str) -> bool {
    !p.is_empty() && Path::new(p).components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// What is wrong with a layout (blocking: not written, not used) without looking at the library.
pub fn problems(l: &Layout) -> Vec<String> {
    let mut out = pattern_problems("movie", &l.movie_pattern);
    out.extend(pattern_problems("episode", &l.episode_pattern));
    let mut seen = std::collections::BTreeSet::new();
    for s in &l.sections {
        if !ROLES.contains(&s.role.as_str()) {
            out.push(format!("section {:?}: role {:?} is not one of {}", s.path, s.role, ROLES.join(", ")));
        }
        if !inside(&s.path) {
            out.push(format!("section {:?}: must be a path inside the library folder, relative, without ..", s.path));
        }
        if !seen.insert(s.path.trim_end_matches('/')) {
            out.push(format!("section {:?} is listed twice", s.path));
        }
    }
    for r in ["movies", "tv"] {
        if l.target(r).is_none() {
            out.push(format!("no section with role {r}: films and series need one each"));
        }
    }
    if l.extras_folder.is_empty() || l.extras_folder.contains('/') {
        out.push("extras_folder must be one folder name".into());
    }
    out
}

/// The layout checked against the library under `root`: per section, how many of its video files the pattern
/// names (extras and files that are not episodes left out), with examples of both. `problems` block the layout;
/// `warnings` are for a person to read.
pub fn check(l: &Layout, root: &Path) -> Value {
    let problems = problems(l);
    let mut warnings = vec![];
    let mut secs = vec![];
    for s in &l.sections {
        let dir = root.join(&s.path);
        let exists = dir.is_dir();
        let mut v = json!({"path": s.path, "role": s.role, "exists": exists});
        if !exists {
            warnings.push(format!("section {:?} does not exist yet (filing will create it)", s.path));
            secs.push(v);
            continue;
        }
        v["entries"] = json!(child_dirs(&dir).len() + library::sorted_dir(&dir).iter().filter(|p| p.is_file()).count());
        let (pattern, kind) = match s.role.as_str() {
            "movies" | "kids_movies" => (&l.movie_pattern, "movie"),
            "tv" | "kids_tv" => (&l.episode_pattern, "episode"),
            _ => {
                secs.push(v);
                continue;
            }
        };
        let (Ok(re), Ok(loose)) = (matcher(pattern), matcher_suffixed(pattern)) else {
            secs.push(v);
            continue;
        };
        let depth = pattern.split('/').count() + 2;
        let mut files = vec![];
        walk(&dir, &dir, depth, &mut files, 20000);
        let files: Vec<String> = files
            .into_iter()
            .filter(|f| !is_extra(f, &l.extras_folder))
            .filter(|f| kind == "movie" || library::episodes_in_name(f.rsplit('/').next().unwrap_or("")).is_some())
            .collect();
        let (ok, bad): (Vec<&String>, Vec<&String>) = files.iter().partition(|f| loose.is_match(f));
        v["files"] = json!(files.len());
        v["matched"] = json!(ok.len());
        v["with_suffix"] = json!(ok.iter().filter(|f| !re.is_match(f)).count());
        v["matching"] = json!(ok.iter().take(3).collect::<Vec<_>>());
        v["not_matching"] = json!(bad.iter().take(5).collect::<Vec<_>>());
        if files.len() >= 4 && ok.len() * 2 < files.len() {
            warnings.push(format!(
                "section {:?}: only {} of {} {} files match the {kind} pattern, e.g. {:?}",
                s.path,
                ok.len(),
                files.len(),
                kind,
                bad.first().map(|b| b.as_str()).unwrap_or("")
            ));
        }
        secs.push(v);
    }
    json!({"sections": secs, "problems": problems, "warnings": warnings})
}

// ---- the librarian's tools ----

/// library_tree: the library folder (or a folder in it) as a listing, a few levels deep, at most `per_dir`
/// entries of each folder ("… N more" for the rest). Read-only, inside `paths.library`.
pub fn tree(a: &Value) -> anyhow::Result<Value> {
    let rel = a.get("path").and_then(Value::as_str).unwrap_or("").trim_matches('/').to_string();
    if !rel.is_empty() && !inside(&rel) {
        return crate::util::refuse(format!("{rel:?} is not a path inside the library"));
    }
    let depth = a.get("depth").and_then(Value::as_u64).unwrap_or(3).clamp(1, 6) as usize;
    let per_dir = a.get("per_dir").and_then(Value::as_u64).unwrap_or(25).clamp(1, 200) as usize;
    let root = config::get().paths.library.clone();
    Ok(tree_at(&root, &rel, depth, per_dir))
}

pub fn tree_at(root: &Path, rel: &str, depth: usize, per_dir: usize) -> Value {
    let base = root.join(rel);
    if !base.is_dir() {
        return json!({"path": rel, "exists": false});
    }
    const MAX: usize = 1500;
    let mut lines = vec![];
    let mut truncated = false;
    fn go(d: &Path, prefix: &str, depth: usize, per_dir: usize, lines: &mut Vec<String>, truncated: &mut bool) {
        let all = library::sorted_dir(d);
        for (i, p) in all.iter().enumerate() {
            if lines.len() >= MAX {
                *truncated = true;
                return;
            }
            if i == per_dir {
                let rest = &all[i..];
                let dirs = rest.iter().filter(|p| p.is_dir()).count();
                lines.push(format!("{prefix}… {} more ({dirs} folders, {} files)", rest.len(), rest.len() - dirs));
                return;
            }
            let n = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if p.is_dir() {
                lines.push(format!("{prefix}{n}/"));
                if depth > 1 {
                    go(p, &format!("{prefix}{n}/"), depth - 1, per_dir, lines, truncated);
                }
            } else {
                lines.push(format!("{prefix}{n}"));
            }
        }
    }
    go(&base, &if rel.is_empty() { String::new() } else { format!("{rel}/") }, depth, per_dir, &mut lines, &mut truncated);
    json!({"path": rel, "exists": true, "entries": lines, "truncated": truncated})
}

/// The librarian's answer as a layout.
pub fn from_answer(a: &Value) -> Layout {
    let st = |k: &str| a.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    Layout {
        sections: a.get("sections").and_then(|s| serde_json::from_value(s.clone()).ok()).unwrap_or_default(),
        movie_pattern: st("movie_pattern"),
        episode_pattern: st("episode_pattern"),
        extras_folder: st("extras_folder"),
    }
}

/// The librarian's answer reviewed: the layout's check, and what is wrong with it (problems, warnings, and
/// examples that are not files in the library or that their pattern does not name).
pub fn review_answer(a: &Value, root: &Path) -> (Value, Vec<String>) {
    let l = from_answer(a);
    let c = check(&l, root);
    let mut issues: Vec<String> = c["problems"].as_array().into_iter().chain(c["warnings"].as_array()).flatten().filter_map(Value::as_str).map(String::from).collect();
    for ex in a.get("examples").and_then(Value::as_array).into_iter().flatten() {
        let f = ex.get("file").and_then(Value::as_str).unwrap_or("").trim_matches('/');
        let kind = ex.get("pattern").and_then(Value::as_str).unwrap_or("");
        if !inside(f) || !root.join(f).is_file() {
            issues.push(format!("example {f:?} is not a file in the library"));
            continue;
        }
        let sec = l.sections.iter().filter(|s| f.starts_with(&format!("{}/", s.path.trim_end_matches('/')))).max_by_key(|s| s.path.len());
        let (Some(sec), Ok(re)) = (sec, matcher(if kind == "episode" { &l.episode_pattern } else { &l.movie_pattern })) else {
            issues.push(format!("example {f:?} is in none of the sections"));
            continue;
        };
        let rest = Path::new(&f[sec.path.trim_end_matches('/').len() + 1..]).with_extension("");
        if !re.is_match(&rest.to_string_lossy()) {
            issues.push(format!("example {f:?}: the {kind} pattern does not name it"));
        }
    }
    (c, issues)
}

// ---- proposals and the settings file ----

/// Sample discs, to show where a layout files things.
fn sample_movie() -> (Vars, Vec<String>) {
    let v: Vars = [("title", "The Princess Bride"), ("year", "1987"), ("tmdb", "2493"), ("imdb", "tt0093779")].map(|(k, v)| (k.to_string(), v.to_string())).into();
    (v, ["Adventure", "Comedy", "Fantasy", "Romance"].map(String::from).to_vec())
}

fn sample_episode() -> Vars {
    [("show", "Mad Men"), ("show_year", "2007"), ("tmdb", "1104"), ("tvdb", "80337"), ("imdb", "tt0804503"), ("season", "2"), ("episode", "1"), ("episode_title", "For Those Who Think Young")]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into()
}

/// Where the two sample discs would be filed under this layout (in this library: an existing show folder is
/// reused).
pub fn samples(l: &Layout, root: &Path) -> Vec<String> {
    let (mv, genres) = sample_movie();
    let mut out = vec![];
    match movie_dest(l, root, false, &mv, &genres) {
        Ok(d) => out.push(format!("a film:    {}", d.dst)),
        Err(e) => out.push(format!("a film:    {e}")),
    }
    let ev = sample_episode();
    match show_folder(l, root, false, &ev, &genres).and_then(|f| episode_dst(l, &f, &ev)) {
        Ok(d) => out.push(format!("an episode: {d}")),
        Err(e) => out.push(format!("an episode: {e}")),
    }
    out
}

/// A layout for a person to read: sections, patterns, the check against the library, sample destinations.
pub fn describe(l: &Layout, root: &Path, c: &Value) -> String {
    let mut t = format!("Library {}\n\nSections:\n", root.display());
    for s in &l.sections {
        let note = if s.note.is_empty() { String::new() } else { format!("  ({})", s.note) };
        t.push_str(&format!("  {:<12} {}{note}\n", s.role, s.path));
    }
    t.push_str(&format!("\nFilms:    {}\nEpisodes: {}\nExtras:   {}/ in the film's or show's folder\n", l.movie_pattern, l.episode_pattern, l.extras_folder));
    t.push_str("\nChecked against the library's files:\n");
    for s in c["sections"].as_array().into_iter().flatten() {
        let path = s["path"].as_str().unwrap_or("");
        if s["exists"] == false {
            t.push_str(&format!("  {path}: does not exist yet\n"));
        } else if let Some(n) = s["files"].as_u64() {
            let sfx = s["with_suffix"].as_u64().unwrap_or(0);
            let sfx = if sfx > 0 { format!(" ({sfx} with a version, part or quality suffix)") } else { String::new() };
            t.push_str(&format!("  {path}: {} of {n} files named by the pattern{sfx}\n", s["matched"]));
            for (k, label) in [("matching", "e.g."), ("not_matching", "not:")] {
                for f in s[k].as_array().into_iter().flatten().take(2) {
                    t.push_str(&format!("      {label} {}\n", f.as_str().unwrap_or("")));
                }
            }
        } else {
            t.push_str(&format!("  {path}: {} entries, not filed into\n", s["entries"]));
        }
    }
    t.push_str("\nNew discs would be filed as\n");
    for x in samples(l, root) {
        t.push_str(&format!("  {x}\n"));
    }
    for (k, head) in [("problems", "Problems (must be fixed)"), ("warnings", "Warnings")] {
        let v: Vec<&str> = c[k].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if !v.is_empty() {
            t.push_str(&format!("\n{head}:\n"));
            for x in v {
                t.push_str(&format!("  - {x}\n"));
            }
        }
    }
    t
}

fn section_array(l: &Layout) -> toml_edit::Array {
    let mut arr = toml_edit::Array::new();
    for s in &l.sections {
        let mut t = toml_edit::InlineTable::new();
        t.insert("path", s.path.as_str().into());
        t.insert("role", s.role.as_str().into());
        if !s.note.is_empty() {
            t.insert("note", s.note.as_str().into());
        }
        arr.push(toml_edit::Value::InlineTable(t));
        arr.iter_mut().last().unwrap().decor_mut().set_prefix("\n    ");
    }
    arr.set_trailing("\n");
    arr.set_trailing_comma(true);
    arr
}

/// Put the layout into a settings file's text: `[library]` sections (with roles), the patterns, extras_folder
/// and `layout_confirmed`; `tv_sections` (the older form) is removed. Everything else is kept as it was.
pub fn write_into(text: &str, l: &Layout, confirmed: &str) -> anyhow::Result<String> {
    let mut doc: toml_edit::DocumentMut = text.parse()?;
    if !doc.contains_table("library") {
        doc["library"] = toml_edit::table();
    }
    let lib = doc["library"].as_table_mut().ok_or_else(|| anyhow::anyhow!("[library] is not a table"))?;
    lib.insert("sections", toml_edit::value(section_array(l)));
    lib.remove("tv_sections");
    lib.insert("movie_pattern", toml_edit::value(l.movie_pattern.as_str()));
    lib.insert("episode_pattern", toml_edit::value(l.episode_pattern.as_str()));
    lib.insert("extras_folder", toml_edit::value(l.extras_folder.as_str()));
    lib.insert("layout_confirmed", toml_edit::value(confirmed));
    Ok(doc.to_string())
}

#[derive(Deserialize)]
struct ProposalFile {
    library: ProposalLib,
}

#[derive(Deserialize)]
struct ProposalLib {
    sections: Vec<Section>,
    movie_pattern: String,
    episode_pattern: String,
    extras_folder: String,
}

pub fn read_proposal(text: &str) -> anyhow::Result<Layout> {
    let p: ProposalFile = toml::from_str(text)?;
    Ok(Layout { sections: p.library.sections, movie_pattern: p.library.movie_pattern, episode_pattern: p.library.episode_pattern, extras_folder: p.library.extras_folder })
}

/// A proposal file: the layout as the settings' [library] keys, the person-readable description as comments.
pub fn proposal_text(l: &Layout, description: &str) -> anyhow::Result<String> {
    let comments: String = description.lines().map(|x| format!("# {x}").trim_end().to_string() + "\n").collect();
    Ok(format!("{comments}\n{}", write_into("", l, "")?.replace("layout_confirmed = \"\"\n", "")))
}

/// Write the layout into the settings file (a copy of the old one kept as <file>.bak). Refuses a layout with
/// problems.
pub fn accept(l: &Layout, settings: &Path) -> anyhow::Result<()> {
    let p = problems(l);
    anyhow::ensure!(p.is_empty(), "the layout has problems, not written:\n  {}", p.join("\n  "));
    let old = std::fs::read_to_string(settings).unwrap_or_default();
    let new = write_into(&old, l, &chrono::Local::now().format("%Y-%m-%d %H:%M").to_string())?;
    if settings.exists() {
        std::fs::copy(settings, settings.with_extension("toml.bak"))?;
    }
    let tmp = settings.with_extension("toml.new");
    std::fs::write(&tmp, new)?;
    std::fs::rename(&tmp, settings)?;
    Ok(())
}

fn run_librarian(describe: Option<&str>) -> anyhow::Result<(PathBuf, Value)> {
    let cfg = config::get();
    let run_dir = cfg.paths.runs.join(format!("library-setup-{}", chrono::Local::now().format("%Y%m%d-%H%M%S")));
    let root = cfg.paths.library.display().to_string();
    let prompt = match describe {
        Some(text) => format!(
            "The user describes their library (the folder {root}) in their own words:\n\n<description>\n{text}\n</description>\n\n\
             Turn this into a layout, check it against the folder with library_tree, and call propose_layout once. \
             Where the folder contradicts the description, follow the folder and say so in `questions`."
        ),
        None => format!("Explore the library (the folder {root}) with library_tree and propose its layout with propose_layout. Start with library_tree on the top folder."),
    };
    let res = crate::identify::run_agent("librarian", &run_dir, "", &prompt, true)?;
    let ans = std::fs::read_to_string(run_dir.join("layout.librarian.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let Some(ans) = ans else {
        anyhow::bail!("the librarian proposed no layout (stop: {}); see {}", crate::tmdb::show(&res["stop_reason"]), run_dir.display());
    };
    Ok((run_dir, ans))
}

pub fn cli(args: &[String]) -> anyhow::Result<()> {
    let cfg = config::get();
    let root = cfg.paths.library.clone();
    let opt = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    match args.first().map(String::as_str) {
        Some("show") => {
            let l = cfg.library.layout();
            let c = check(&l, &root);
            let when = if cfg.library.layout_confirmed.is_empty() { "not confirmed: the defaults or hand-written".to_string() } else { format!("confirmed {}", cfg.library.layout_confirmed) };
            println!("Layout in use ({when}), from {}\n", config::path().display());
            print!("{}", describe(&l, &root, &c));
            Ok(())
        }
        Some("setup") => {
            if let Some(f) = opt("--accept") {
                let l = read_proposal(&std::fs::read_to_string(&f).map_err(|e| anyhow::anyhow!("{f}: {e}"))?)?;
                accept(&l, &config::path())?;
                println!("Layout written to {} (the old file is {}.bak)", config::path().display(), config::path().display());
                return Ok(());
            }
            let (run_dir, ans) = run_librarian(opt("--describe").as_deref())?;
            let l = from_answer(&ans);
            let c = check(&l, &root);
            let mut text = describe(&l, &root, &c);
            if let Some(k) = ans.get("kids").and_then(Value::as_str).filter(|k| !k.is_empty()) {
                text.push_str(&format!("\nKids: {k}\n"));
            }
            let qs: Vec<&str> = ans.get("questions").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
            if !qs.is_empty() {
                text.push_str("\nQuestions the folder could not answer:\n");
                for q in qs {
                    text.push_str(&format!("  - {q}\n"));
                }
            }
            if let Some(n) = ans.get("notes").and_then(Value::as_str).filter(|n| !n.is_empty()) {
                text.push_str(&format!("\nThe librarian's notes: {n}\n"));
            }
            let file = run_dir.join("proposal.toml");
            std::fs::write(&file, proposal_text(&l, &text)?)?;
            println!("{text}\nProposal: {}", file.display());
            let blocked = !problems(&l).is_empty();
            if blocked {
                println!("The proposal has problems: edit {} and accept it with `disc-ripper library setup --accept {}`.", file.display(), file.display());
                return Ok(());
            }
            if std::io::stdin().is_terminal() {
                print!("Write this layout to {}? [y/N] ", config::path().display());
                std::io::Write::flush(&mut std::io::stdout())?;
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                if matches!(line.trim(), "y" | "Y" | "yes") {
                    accept(&l, &config::path())?;
                    println!("Written.");
                    return Ok(());
                }
                println!("Not written.");
            }
            println!("To use it (edit it first if you like): disc-ripper library setup --accept {}", file.display());
            Ok(())
        }
        _ => anyhow::bail!("usage: disc-ripper library setup [--describe TEXT] | setup --accept FILE | show"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn vars(kv: &[(&str, &str)]) -> Vars {
        kv.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn default_layout() -> Layout {
        crate::config::Library::default().layout()
    }

    #[test]
    fn patterns_render() {
        let (mv, _) = sample_movie();
        assert_eq!(render(DEFAULT_MOVIE, &mv).unwrap(), ["The Princess Bride (1987)", "The Princess Bride (1987)"]);
        assert_eq!(render(DEFAULT_MOVIE, &vars(&[("title", "Amelie")])).unwrap(), ["Amelie", "Amelie"]);
        let plex = "{title} ({year})< {{tmdb-{tmdb}}}>/{title} ({year})< {{tmdb-{tmdb}}}>";
        assert_eq!(render(plex, &mv).unwrap()[1], "The Princess Bride (1987) {tmdb-2493}");
        assert_eq!(render(plex, &vars(&[("title", "X"), ("year", "2001")])).unwrap()[1], "X (2001)");
        let ev = sample_episode();
        assert_eq!(render("Season {season:02}/{show} {season}x{episode:02}", &ev).unwrap(), ["Season 02", "Mad Men 2x01"]);
        assert_eq!(render("{absolute:000}", &vars(&[("absolute", "7")])).unwrap(), ["007"]);
        // A value outside <...> that is empty leaves the rest; empty parts are dropped.
        assert_eq!(render("{genre}/{title}", &vars(&[("title", "T")])).unwrap(), ["T"]);
        // ... and what it leaves behind goes too (patterns written without <...>).
        let p = "{show} ({show_year}) [tvdbid-{tvdb}]/{show} ({show_year}) - s{season:02}e{episode:02} - {episode_title}";
        let mut ev = sample_episode();
        assert_eq!(render(p, &ev).unwrap(), ["Mad Men (2007) [tvdbid-80337]", "Mad Men (2007) - s02e01 - For Those Who Think Young"]);
        for k in ["episode_title", "show_year", "tvdb"] {
            ev.remove(k);
        }
        assert_eq!(render(p, &ev).unwrap(), ["Mad Men", "Mad Men - s02e01"]);
        assert_eq!(render("{title} {{tmdb-{tmdb}}} - {title} ({year})", &vars(&[("title", "T")])).unwrap(), ["T - T"]);
        assert_eq!(render("{show} {season}x{episode:02} {episode_title}", &vars(&[("show", "S"), ("season", "1"), ("episode", "3")])).unwrap(), ["S 1x03"]);
        assert_eq!(clean_value("Star Wars: Episode II"), "Star Wars - Episode II");
        for bad in ["{title", "title}", "<{title}", "{title}>", "<a<b>>", "{}", "{season:xx}"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn pattern_checks() {
        assert!(pattern_problems("movie", DEFAULT_MOVIE).is_empty());
        assert!(pattern_problems("episode", DEFAULT_EPISODE).is_empty());
        assert!(pattern_problems("movie", "{name} ({year})")[0].contains("unknown value {name}"));
        assert!(pattern_problems("movie", "{year}").iter().any(|p| p.contains("needs {title}")));
        assert!(pattern_problems("episode", "{show} - s{season:02}e{episode:02}").iter().any(|p| p.contains("show folder")));
        assert!(pattern_problems("episode", "{show}/Season {season}//x {episode}").iter().any(|p| p.contains("empty folder")));
        let re = matcher(DEFAULT_EPISODE).unwrap();
        assert!(re.is_match("Mad Men (2007)/Season 02/Mad Men (2007) - s02e01 - For Those Who Think Young"));
        assert!(re.is_match("Mad Men/Season 02/Mad Men - s02e01"));
        assert!(!re.is_match("Mad Men/Season 2/Mad Men 2x01"));
        let re = matcher("{title} ({year}) [tmdbid-{tmdb}]/{title} ({year}) [tmdbid-{tmdb}]").unwrap();
        assert!(re.is_match("Spirited Away (2001) [tmdbid-129]/Spirited Away (2001) [tmdbid-129]"));
        assert!(!re.is_match("Spirited Away (2001)/Spirited Away (2001)"));
    }

    /// The defaults file exactly where filing always has.
    #[test]
    fn defaults_keep_todays_paths() {
        let l = default_layout();
        assert_eq!(l.target("movies"), Some("movies"));
        assert_eq!(l.target("kids_tv"), Some("kids_tv"));
        assert_eq!(l.tv_paths(), ["tv", "kids_tv"]);
        let tmp = tempfile::tempdir().unwrap();
        let (mv, g) = sample_movie();
        let d = movie_dest(&l, tmp.path(), false, &mv, &g).unwrap();
        assert_eq!(d, Dest { section: "movies".into(), folder: "movies/The Princess Bride (1987)".into(), dst: "movies/The Princess Bride (1987)/The Princess Bride (1987).mkv".into(), lookup: "movies".into() });
        assert_eq!(movie_dest(&l, tmp.path(), true, &mv, &g).unwrap().section, "kids_movies");
        let ev = sample_episode();
        let f = show_folder(&l, tmp.path(), true, &ev, &g).unwrap();
        assert_eq!(f, "kids_tv/Mad Men (2007)");
        assert_eq!(episode_dst(&l, &f, &ev).unwrap(), "kids_tv/Mad Men (2007)/Season 02/Mad Men (2007) - s02e01 - For Those Who Think Young.mkv");
        // An existing folder of the show is reused, with its own name in the file names (today's rule).
        fs::create_dir_all(tmp.path().join("tv/Mad Men (2007) {tvdb-80337}/Season 01")).unwrap();
        let f = show_folder(&l, tmp.path(), true, &ev, &g).unwrap();
        assert_eq!(f, "tv/Mad Men (2007) {tvdb-80337}");
        let mut no_title = ev.clone();
        no_title.remove("episode_title");
        assert_eq!(episode_dst(&l, &f, &no_title).unwrap(), "tv/Mad Men (2007) {tvdb-80337}/Season 02/Mad Men (2007) {tvdb-80337} - s02e01.mkv");
    }

    #[test]
    fn example_settings_are_the_defaults() {
        let cfg: crate::config::Config = toml::from_str(include_str!("../config.example.toml")).unwrap();
        assert_eq!(cfg.library.layout(), default_layout());
    }

    #[test]
    fn older_settings_get_roles() {
        let lib: crate::config::Library = toml::from_str(r#"sections = ["movies", "films-4k", "tv", "anime"]
tv_sections = ["tv", "anime"]"#).unwrap();
        let roles: Vec<(String, String)> = lib.section_list().into_iter().map(|s| (s.path, s.role)).collect();
        assert_eq!(roles, [("movies", "movies"), ("films-4k", "other"), ("tv", "tv"), ("anime", "tv")].map(|(a, b)| (a.to_string(), b.to_string())));
        let lib: crate::config::Library = toml::from_str(r#"sections = [{ path = "Movies/Regular", role = "movies" }, "kids_movies", { path = "TV", role = "tv", note = "n" }]"#).unwrap();
        let l = lib.layout();
        assert_eq!(l.target("kids_movies"), Some("kids_movies"));
        assert_eq!(l.sections[2].note, "n");
        assert_eq!(l.movie_pattern, DEFAULT_MOVIE);
    }

    #[test]
    fn layout_problems() {
        let mut l = default_layout();
        assert!(problems(&l).is_empty());
        l.sections.push(Section { path: "../etc".into(), role: "films".into(), note: String::new() });
        l.sections.push(Section { path: "tv".into(), role: "tv".into(), note: String::new() });
        let p = problems(&l).join("\n");
        assert!(p.contains("role \"films\"") && p.contains("relative, without ..") && p.contains("listed twice"), "{p}");
        let l = Layout { sections: vec![Section { path: "m".into(), role: "movies".into(), note: String::new() }], ..default_layout() };
        assert!(problems(&l).iter().any(|p| p.contains("role tv")));
    }

    #[test]
    fn settings_file_keeps_the_rest() {
        let old = "# my settings\n[paths]\nlibrary = \"/srv\" # where\n\n[library]\nsections = [\"movies\"]\ntv_sections = [\"tv\"]\nkids_split = false\n\n[tmdb]\nregion = \"GB\"\n";
        let l = Layout {
            sections: vec![
                Section { path: "Movies/Regular".into(), role: "movies".into(), note: String::new() },
                Section { path: "TV Shows/Regular".into(), role: "tv".into(), note: "a \"quoted\" note".into() },
            ],
            movie_pattern: "{title} ({year}) {{tmdb-{tmdb}}}/{title} ({year}) {{tmdb-{tmdb}}}".into(),
            episode_pattern: DEFAULT_EPISODE.into(),
            extras_folder: "Other".into(),
        };
        let new = write_into(old, &l, "2026-12-18 12:00").unwrap();
        assert!(new.starts_with("# my settings\n[paths]\nlibrary = \"/srv\" # where\n"), "{new}");
        let cfg: crate::config::Config = toml::from_str(&new).unwrap();
        assert_eq!(cfg.library.layout(), l);
        assert!(!cfg.library.kids_split);
        assert_eq!(cfg.tmdb.region, "GB");
        assert_eq!(cfg.library.layout_confirmed, "2026-12-18 12:00");
        assert!(!new.contains("tv_sections"));
        // A proposal file reads back to the same layout; its description is comments.
        let p = proposal_text(&l, "Library /srv\n\nSections:").unwrap();
        assert!(p.starts_with("# Library /srv\n#\n# Sections:\n"));
        assert_eq!(read_proposal(&p).unwrap(), l);
        // accept() writes the file and keeps the old one; a layout with problems is refused.
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("disc-ripper.toml");
        fs::write(&f, old).unwrap();
        accept(&l, &f).unwrap();
        assert_eq!(fs::read_to_string(f.with_extension("toml.bak")).unwrap(), old);
        let cfg: crate::config::Config = toml::from_str(&fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(cfg.library.layout(), l);
        let bad = Layout { movie_pattern: "{name}".into(), ..l.clone() };
        assert!(accept(&bad, &f).is_err());
        assert_eq!(read_proposal(&fs::read_to_string(&f).unwrap()).unwrap(), l);
    }

    // ---- the library fixtures (tests/fixtures/libraries) ----

    fn st<'a>(v: &'a toml::Value, k: &str) -> &'a str {
        v.get(k).and_then(|x| x.as_str()).unwrap_or("")
    }

    /// A fixture's tree as empty files under `root` (a mergerfs pool's branches also at the pool path).
    pub fn build(dir: &Path, root: &Path) -> toml::Value {
        let layout: toml::Value = toml::from_str(&fs::read_to_string(dir.join("layout.toml")).unwrap()).unwrap();
        let tree: Vec<String> = fs::read_to_string(dir.join("tree.txt")).unwrap().lines().map(String::from).collect();
        let mut vis = tree.clone();
        if let Some(pool) = layout.get("pool") {
            let p = st(pool, "path").trim_end_matches('/');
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

    /// The fixture's known answer as our layout: kind + audience -> role, the descriptive templates as patterns
    /// (sections relative to the filesystem root, which the test's library folder stands for).
    fn fixture_layout(fx: &toml::Value) -> Layout {
        let naming = &fx["naming"];
        let sections = fx["sections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                let role = match (st(s, "kind"), st(s, "audience")) {
                    ("movies", "kids") => "kids_movies",
                    ("tv", "kids") => "kids_tv",
                    ("movies", _) => "movies",
                    ("tv", _) => "tv",
                    _ => "other",
                };
                Section { path: st(s, "path").trim_matches('/').to_string(), role: role.into(), note: String::new() }
            })
            .collect();
        Layout { sections, movie_pattern: st(naming, "movie").into(), episode_pattern: st(naming, "episode").into(), extras_folder: st(naming, "extras_unknown").into() }
    }

    fn fixtures() -> Vec<PathBuf> {
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/libraries");
        let mut v: Vec<PathBuf> = fs::read_dir(&fx).unwrap().map(|e| e.unwrap().path()).collect();
        v.sort();
        v
    }

    /// Every layout of the research fixtures, written as our sections and patterns, files the two test discs
    /// where the fixture's `[[expect]]` says (exactly, or as a prefix where the fixture leaves a quality suffix or
    /// an episode title open), and finds the film already filed exactly where it expects `already_exists`.
    #[test]
    fn fixture_layouts_file_where_expected() {
        let mut checked = vec![];
        let mut skipped = vec![];
        for dir in fixtures() {
            let name = dir.file_name().unwrap().to_string_lossy().into_owned();
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let fx = build(&dir, root);
            let l = fixture_layout(&fx);
            for x in fx["expect"].as_array().unwrap() {
                let kind = st(x, "kind");
                let main = st(x, "main");
                let pattern = if kind == "movie" { &l.movie_pattern } else { &l.episode_pattern };
                if parse(pattern).is_err() || pattern.starts_with("unknown") {
                    skipped.push(format!("{name} {kind}"));
                    continue;
                }
                // Which section of the kind the fixture files into (a kids or 4K one is the test's choice).
                let sec = st(x, "main").trim_start_matches('/');
                let mut l = l.clone();
                let target = l.sections.iter().filter(|s| sec.starts_with(&format!("{}/", s.path))).max_by_key(|s| s.path.len()).unwrap().clone();
                l.sections.retain(|s| s.path != target.path);
                l.sections.insert(0, target.clone());
                let kids = target.role.starts_with("kids_");
                let got = if kind == "movie" {
                    let mv = vars(&[("title", "The Princess Bride"), ("year", "1987"), ("tmdb", "2493"), ("imdb", "tt0093779")]);
                    let g = ["Adventure", "Comedy", "Fantasy", "Romance"].map(String::from);
                    let d = movie_dest(&l, root, kids, &mv, &g).unwrap();
                    let found = library::film_in_section(&root.join(&d.lookup), &library::Film { title: "The Princess Bride", year: Some(1987), tmdb: Some(2493), imdb: Some("tt0093779") });
                    assert_eq!(found.is_some(), st(x, "hold") == "already_exists", "{name}: {found:?}");
                    d.dst
                } else {
                    let ev = vars(&[("show", "Mad Men"), ("show_year", "2007"), ("tmdb", "1104"), ("tvdb", "80337"), ("season", "2"), ("episode", "1"), ("episode_title", "For Those Who Think Young")]);
                    let f = show_folder(&l, root, kids, &ev, &[]).unwrap();
                    episode_dst(&l, &f, &ev).unwrap()
                };
                let got = format!("/{got}");
                if st(x, "match") == "prefix" {
                    assert!(got.starts_with(main), "{name} {kind}: {got} does not start with {main}");
                } else {
                    assert_eq!(got, main, "{name} {kind}");
                }
                checked.push(format!("{name} {kind}"));
            }
        }
        eprintln!("checked {}: {checked:?}\nskipped {}: {skipped:?}", checked.len(), skipped.len());
        assert_eq!(checked.len() + skipped.len(), 22);
        assert!(checked.len() >= 20, "{skipped:?}");
    }

    /// What `fixture_layouts_match_their_trees` measured (docs/library-layout.md explains the misses: untagged
    /// older entries, scene names, flat files beside folders, date-based and title-less episodes).
    const EXPECTED_MATCHES: [&str; 11] = [
        "arm-completed: films 3/4, episodes 0/0",
        "disc-folders-iso: films 4/4, episodes 2/2",
        "genre-and-disc-volumes: films 8/10, episodes 3/3",
        "jellyfin-official: films 6/8, episodes 3/6",
        "kodi-flat: films 3/9, episodes 5/5",
        "mergerfs-multidisk: films 6/6, episodes 6/6",
        "plex-kids-nested: films 7/9, episodes 9/9",
        "plex-many-libraries: films 10/10, episodes 7/7",
        "plex-official: films 4/7, episodes 4/8",
        "trash-synology-jellyfin: films 4/5, episodes 9/9",
        "trash-unraid-plex: films 5/6, episodes 4/5",
    ];

    /// The check of each fixture's own layout against its own tree: how many of the films and episodes the
    /// patterns name. Printed for docs/library-layout.md.
    #[test]
    fn fixture_layouts_match_their_trees() {
        let mut rows = vec![];
        for dir in fixtures() {
            let name = dir.file_name().unwrap().to_string_lossy().into_owned();
            let tmp = tempfile::tempdir().unwrap();
            let fx = build(&dir, tmp.path());
            let l = fixture_layout(&fx);
            let c = check(&l, tmp.path());
            let (mut m, mut n) = ([0u64; 2], [0u64; 2]);
            for s in c["sections"].as_array().unwrap() {
                let i = usize::from(s["role"].as_str().unwrap().ends_with("tv"));
                m[i] += s["matched"].as_u64().unwrap_or(0);
                n[i] += s["files"].as_u64().unwrap_or(0);
            }
            rows.push(format!("{name}: films {}/{}, episodes {}/{}", m[0], n[0], m[1], n[1]));
        }
        eprintln!("{}", rows.join("\n"));
        assert_eq!(rows, EXPECTED_MATCHES);
    }

    #[test]
    fn tree_listing() {
        let tmp = tempfile::tempdir().unwrap();
        build(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/libraries/plex-many-libraries"), tmp.path());
        let t = tree_at(tmp.path(), "srv/media", 2, 3);
        let e: Vec<&str> = t["entries"].as_array().unwrap().iter().map(|x| x.as_str().unwrap()).collect();
        assert_eq!(e[0], "srv/media/concerts/");
        assert_eq!(e[1], "srv/media/concerts/Stop Making Sense (1984)/");
        assert!(e.iter().any(|x| x.starts_with("srv/media/… 8 more (8 folders, 0 files)")), "{e:?}");
        assert_eq!(tree_at(tmp.path(), "nope", 2, 3)["exists"], false);
    }

    #[test]
    fn librarian_answer_review() {
        let tmp = tempfile::tempdir().unwrap();
        build(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/libraries/plex-kids-nested"), tmp.path());
        let good = json!({
            "sections": [
                {"path": "mnt/media/Movies/Regular", "role": "movies"}, {"path": "mnt/media/Movies/Kids", "role": "kids_movies"},
                {"path": "mnt/media/TV Shows/Regular", "role": "tv"}, {"path": "mnt/media/TV Shows/Kids", "role": "kids_tv"}],
            "movie_pattern": "{title} ({year})/{title} ({year})",
            "episode_pattern": "{show}/Season {season}/{show} - s{season:02}e{episode:02}",
            "extras_folder": "Other",
            "examples": [{"file": "mnt/media/Movies/Kids/Paddington (2014)/Paddington (2014).mkv", "pattern": "movie"},
                         {"file": "mnt/media/TV Shows/Kids/Bluey/Season 1/Bluey - s01e01.mkv", "pattern": "episode"}],
            "notes": ""
        });
        let (c, issues) = review_answer(&good, tmp.path());
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(c["sections"][2]["matched"], 6);
        // Regular's films: Aliens' Special Edition counts (a version suffix); a scene name and a flat file do not.
        assert_eq!((c["sections"][0]["files"].as_u64(), c["sections"][0]["matched"].as_u64(), c["sections"][0]["with_suffix"].as_u64()), (Some(5), Some(3), Some(1)));
        let mut bad = good.clone();
        bad["examples"][0]["file"] = json!("mnt/media/Movies/Kids/Nope.mkv");
        bad["episode_pattern"] = json!("{show}/Season {season:02}/{show} - S{season:02}E{episode:02}");
        bad["sections"][0]["path"] = json!("mnt/media/Movies");
        let (_, issues) = review_answer(&bad, tmp.path());
        let all = issues.join("\n");
        assert!(all.contains("Nope.mkv\" is not a file") && all.contains("only 0 of") && all.contains("\"mnt/media/Movies\": only 0 of 9"), "{all}");
    }
}
