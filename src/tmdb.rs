//! TMDb search, details, seasons, episode groups. (owner: ops worker)
//!
//! Read-only GETs against api.themoviedb.org/3 with the configured key; the op results keep the keys the
//! Python tools returned (the agent prompts read them).

use crate::config;
use crate::util::refuse;
use serde_json::{Map, Value, json};
use std::sync::OnceLock;
use std::time::Duration;

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(20))).build().into())
}

/// GET `path` (e.g. "movie/550") with `params`. Refused when no key is configured.
pub fn get(path: &str, params: &[(&str, String)]) -> anyhow::Result<Value> {
    let key = config::get().tmdb_key();
    if key.is_empty() {
        return refuse("no TMDb API key configured ([tmdb] api_key or TMDB_API_KEY)");
    }
    let url = format!("https://api.themoviedb.org/3/{path}");
    let mut pairs: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
    pairs.push(("api_key", &key));
    let lang = &config::get().tmdb.language;
    if !lang.is_empty() && !params.iter().any(|(k, _)| *k == "language") {
        pairs.push(("language", lang));
    }
    // The error never carries the URL, which holds the key.
    let mut resp = agent()
        .get(&url)
        .query_pairs(pairs)
        .header("Accept", "application/json")
        .call()
        .map_err(|e| anyhow::anyhow!("TMDb {path}: {e}"))?;
    resp.body_mut().read_json::<Value>().map_err(|e| anyhow::anyhow!("TMDb {path}: {e}"))
}

/// TMDb's episode group types.
pub fn group_type(t: &Value) -> Value {
    match t.as_i64() {
        Some(1) => "original air date".into(),
        Some(2) => "absolute".into(),
        Some(3) => "DVD".into(),
        Some(4) => "digital".into(),
        Some(5) => "story arc".into(),
        Some(6) => "production".into(),
        Some(7) => "TV".into(),
        _ => t.clone(),
    }
}

/// A Value as display text, the way Python's f-string shows it (None for null).
pub fn show(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub(crate) fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// `v[k]` or null.
pub(crate) fn g(v: &Value, k: &str) -> Value {
    v.get(k).cloned().unwrap_or(Value::Null)
}

/// The first `n` characters.
pub(crate) fn head(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// A JSON integer argument (number or numeric string).
pub fn int_arg(a: &Value, k: &str) -> anyhow::Result<i64> {
    match a.get(k) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).ok_or_else(|| anyhow::anyhow!("`{k}` is not an integer")),
        Some(Value::String(s)) => s.trim().parse().map_err(|_| anyhow::anyhow!("`{k}` is not an integer: {s:?}")),
        _ => Err(anyhow::anyhow!("missing `{k}`")),
    }
}

fn names(v: &Value, list: &str, field: &str) -> Vec<Value> {
    v.get(list).and_then(Value::as_array).map(|a| a.iter().map(|x| g(x, field)).collect()).unwrap_or_default()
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

/// tmdb_search: id, title, date, overview start of up to 10 movies or shows.
pub fn search(a: &Value) -> anyhow::Result<Value> {
    let kind = if a.get("kind").and_then(Value::as_str) == Some("tv") { "tv" } else { "movie" };
    let Some(query) = a.get("query").and_then(Value::as_str) else { return refuse("give `query`") };
    let mut params = vec![("query", query.to_string())];
    if truthy(a.get("year")) {
        params.push((if kind == "movie" { "year" } else { "first_air_date_year" }, show(&a["year"])));
    }
    let r = get(&format!("search/{kind}"), &params)?;
    let results: Vec<Value> = r
        .get("results")
        .and_then(Value::as_array)
        .map(|v| v.iter().take(10).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .map(|x| {
            let title = if !s(x, "title").is_empty() { g(x, "title") } else { g(x, "name") };
            let date = if !s(x, "release_date").is_empty() { g(x, "release_date") } else { g(x, "first_air_date") };
            json!({"id": g(x, "id"), "title": title, "date": date, "overview": head(s(x, "overview"), 200)})
        })
        .collect();
    Ok(json!({"results": results}))
}

/// The country certifications and ratings are read for (`tmdb.region`).
pub fn region() -> &'static str {
    &config::get().tmdb.region
}

/// The region's certifications of a movie (from append_to_response=release_dates), in TMDb's order.
pub fn us_certifications(r: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for c in r.pointer("/release_dates/results").and_then(Value::as_array).into_iter().flatten() {
        if s(c, "iso_3166_1") != region() {
            continue;
        }
        for d in c.get("release_dates").and_then(Value::as_array).into_iter().flatten() {
            let cert = s(d, "certification");
            if !cert.is_empty() {
                out.push(cert.to_string());
            }
        }
    }
    out
}

/// tmdb_details: runtime, genres, US certification, collection, alternative titles, overview.
pub fn details(a: &Value) -> anyhow::Result<Value> {
    let id = int_arg(a, "id")?;
    if a.get("kind").and_then(Value::as_str) != Some("tv") {
        let r = get(&format!("movie/{id}"), &[("append_to_response", "release_dates,alternative_titles".into())])?;
        let cert: Vec<String> = us_certifications(&r).into_iter().take(3).collect();
        let alt: Vec<Value> = names(r.get("alternative_titles").unwrap_or(&Value::Null), "titles", "title").into_iter().take(10).collect();
        return Ok(json!({
            "id": g(&r, "id"), "title": g(&r, "title"), "original_title": g(&r, "original_title"),
            "date": g(&r, "release_date"), "runtime_min": g(&r, "runtime"), "genres": names(&r, "genres", "name"),
            "us_certification": cert, "collection": r.pointer("/belongs_to_collection/name").cloned().unwrap_or(Value::Null),
            "alternative_titles": alt, "overview": head(s(&r, "overview"), 700),
        }));
    }
    let r = get(&format!("tv/{id}"), &[])?;
    Ok(json!({
        "id": g(&r, "id"), "title": g(&r, "name"), "date": g(&r, "first_air_date"),
        "episode_runtime_min": g(&r, "episode_run_time"), "genres": names(&r, "genres", "name"),
        "seasons": g(&r, "number_of_seasons"), "overview": head(s(&r, "overview"), 700),
    }))
}

/// The show's episode groups, shaped for the agent; empty when TMDb fails (they are a help, never a reason to fail).
pub fn episode_groups(sid: i64) -> Vec<Value> {
    let Ok(r) = get(&format!("tv/{sid}/episode_groups"), &[]) else { return vec![] };
    r.get("results")
        .and_then(Value::as_array)
        .map(|v| {
            v.iter()
                .map(|x| json!({"id": g(x, "id"), "name": g(x, "name"), "type": group_type(&g(x, "type")), "episodes": g(x, "episode_count")}))
                .collect()
        })
        .unwrap_or_default()
}

/// A group's episodes sorted by their `order`.
pub fn sorted_by_order(eps: Option<&Value>) -> Vec<Value> {
    let mut v: Vec<Value> = eps.and_then(Value::as_array).cloned().unwrap_or_default();
    v.sort_by_key(|x| x.get("order").and_then(Value::as_i64).unwrap_or(0));
    v
}

/// How much of an episode's synopsis tmdb_season gives: enough to hold the whole of almost every TMDb synopsis,
/// which is what the agent compares story frames against when an episode shows no title card.
const OVERVIEW_CHARS: usize = 700;

/// "Actor as Character" for the guest stars TMDb gives a character name, up to 8: who to look for in story frames.
fn guest_characters(e: &Value) -> Vec<String> {
    e.get("guest_stars")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|x| {
            let (n, c) = (s(x, "name").trim(), s(x, "character").trim());
            (!n.is_empty() && !c.is_empty()).then(|| format!("{n} as {c}"))
        })
        .take(8)
        .collect()
}

/// tmdb_season: every episode of one season (number, title, air date, runtime, synopsis start, crew), the show's
/// episode groups, and with `group`, the season renumbered in that group's order (`aired_as` the aired number).
pub fn season(a: &Value) -> anyhow::Result<Value> {
    let sid = int_arg(a, "id")?;
    let season = int_arg(a, "season")?;
    let r = get(&format!("tv/{sid}/season/{season}"), &[])?;
    let mut by_id: Vec<(Value, Value)> = Vec::new();
    let mut eps = Vec::new();
    for e in r.get("episodes").and_then(Value::as_array).into_iter().flatten() {
        let crew: Vec<&Value> = e.get("crew").and_then(Value::as_array).map(|c| c.iter().collect()).unwrap_or_default();
        let directors: Vec<Value> = crew.iter().filter(|c| s(c, "job") == "Director").map(|c| g(c, "name")).collect();
        let writers: Vec<Value> = crew.iter().filter(|c| s(c, "department") == "Writing").map(|c| g(c, "name")).collect();
        let guests: Vec<Value> = names(e, "guest_stars", "name").into_iter().take(8).collect();
        let ep = json!({
            "episode": g(e, "episode_number"), "title": g(e, "name"), "air_date": g(e, "air_date"),
            "runtime_min": g(e, "runtime"), "overview": head(s(e, "overview"), OVERVIEW_CHARS),
            "directors": directors, "writers": writers, "guest_stars": guests,
            "guest_characters": guest_characters(e),
        });
        by_id.push((g(e, "id"), ep.clone()));
        eps.push(ep);
    }
    let mut out = json!({
        "show_id": sid, "season": season, "name": g(&r, "name"), "order": "aired (TMDb default)",
        "episode_groups": episode_groups(sid), "episodes": eps,
    });
    if truthy(a.get("group")) {
        let group = show(&a["group"]);
        let gd = get(&format!("tv/episode_group/{group}"), &[])?;
        let parts: Vec<&Value> = gd.get("groups").and_then(Value::as_array).map(|v| v.iter().collect()).unwrap_or_default();
        let word = regex::Regex::new(&format!(r"\b{season}\b")).unwrap();
        let mut part: Vec<&&Value> = parts.iter().filter(|x| x.get("order").and_then(Value::as_i64) == Some(season)).collect();
        if part.is_empty() {
            part = parts.iter().filter(|x| word.is_match(s(x, "name"))).collect();
        }
        let Some(part) = part.first() else {
            let names: Vec<String> = parts.iter().map(|x| format!("{:?}", s(x, "name"))).collect();
            return refuse(format!("episode group {group} has no part for season {season}: [{}]", names.join(", ")));
        };
        let mut reordered = Vec::new();
        for (i, x) in sorted_by_order(part.get("episodes")).iter().enumerate() {
            let id = g(x, "id");
            let mut base = by_id
                .iter()
                .find(|(k, _)| *k == id)
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| json!({"title": g(x, "name"), "air_date": g(x, "air_date"), "overview": head(s(x, "overview"), OVERVIEW_CHARS)}));
            let m: &mut Map<String, Value> = base.as_object_mut().unwrap();
            m.insert("episode".into(), json!(i + 1));
            let sn = x.get("season_number").and_then(Value::as_i64).unwrap_or(0);
            let en = x.get("episode_number").and_then(Value::as_i64).unwrap_or(0);
            m.insert("aired_as".into(), json!(format!("s{sn:02}e{en:02}")));
            reordered.push(base);
        }
        out["order"] = json!(format!("{} ({} order, group {group})", show(&g(&gd, "name")), show(&group_type(&g(&gd, "type")))));
        out["episodes"] = Value::Array(reordered);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_characters_pairs_actors_with_their_parts() {
        let e = json!({"guest_stars": [
            {"name": "Cathianne Blore", "character": "Stormer"},
            {"name": "Townsend Coleman", "character": "Craig Phillips"},
            {"name": "No Part", "character": ""},
            {"name": "", "character": "Nobody"}
        ]});
        assert_eq!(guest_characters(&e), vec!["Cathianne Blore as Stormer", "Townsend Coleman as Craig Phillips"]);
        assert!(guest_characters(&json!({})).is_empty());
    }
}
