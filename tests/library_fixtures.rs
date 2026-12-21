//! Checks the library-layout fixtures in tests/fixtures/libraries:
//! each is a tree listing plus a layout.toml whose known answers agree with the tree.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

const SERVERS: &[&str] = &["plex", "jellyfin", "kodi", "emby", "any"];
const KINDS: &[&str] = &["movies", "tv", "other"];
const NAMING_KEYS: &[&str] = &["movie", "episode", "edition", "id_tag", "extras", "extras_unknown", "specials", "multi_episode"];

fn s<'a>(v: &'a toml::Value, k: &str) -> &'a str {
    v.get(k).and_then(|x| x.as_str()).unwrap_or_else(|| panic!("missing string {k}"))
}

/// The tree as the agent would see it: a mergerfs pool shows every branch's files under the pool path.
fn visible(tree: &[String], layout: &toml::Value) -> Vec<String> {
    let mut out = tree.to_vec();
    if let Some(pool) = layout.get("pool") {
        let p = s(pool, "path").trim_end_matches('/');
        for b in pool["branches"].as_array().unwrap() {
            let b = b.as_str().unwrap();
            out.extend(tree.iter().filter_map(|l| l.strip_prefix(b)).filter(|r| r.starts_with('/')).map(|r| format!("{p}{r}")));
        }
    }
    out
}

#[test]
fn library_layout_fixtures() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/libraries");
    let mut names = Vec::new();
    for e in fs::read_dir(&root).unwrap() {
        let dir = e.unwrap().path();
        if !dir.is_dir() {
            continue;
        }
        let name = dir.file_name().unwrap().to_str().unwrap().to_string();
        let tree: Vec<String> = fs::read_to_string(dir.join("tree.txt")).unwrap().lines().map(String::from).collect();
        assert!((15..=30).contains(&tree.len()), "{name}: {} paths, want 15 to 30", tree.len());
        let mut seen = HashSet::new();
        for l in &tree {
            assert!(l.starts_with('/') && !l.contains("//") && l.trim() == l, "{name}: bad path {l:?}");
            assert!(!l.split('/').any(|c| c == ".." || c == "."), "{name}: relative component in {l:?}");
            assert!(seen.insert(l), "{name}: duplicate {l:?}");
        }
        let layout: toml::Value = toml::from_str(&fs::read_to_string(dir.join("layout.toml")).unwrap()).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(s(&layout, "name"), name);
        assert!(SERVERS.contains(&s(&layout, "server")), "{name}: server");
        assert!(!layout["sources"].as_array().unwrap().is_empty(), "{name}: sources");
        for k in ["uid", "gid"] {
            assert!(layout["owner"][k].as_integer().is_some(), "{name}: owner.{k}");
        }
        for k in NAMING_KEYS {
            s(&layout["naming"], k);
        }
        let vis = visible(&tree, &layout);
        let sections: Vec<&str> = layout["sections"].as_array().unwrap().iter().map(|x| s(x, "path")).collect();
        for (sec, v) in sections.iter().zip(layout["sections"].as_array().unwrap()) {
            assert!(KINDS.contains(&s(v, "kind")), "{name}: kind of {sec}");
            let pre = format!("{}/", sec.trim_end_matches('/'));
            assert!(vis.iter().any(|l| l.starts_with(&pre)), "{name}: section {sec} has nothing in the tree");
        }
        let expects = layout["expect"].as_array().unwrap();
        for kind in ["movie", "tv"] {
            assert!(expects.iter().any(|x| s(x, "kind") == kind), "{name}: no {kind} expectation");
        }
        for x in expects {
            let main = s(x, "main");
            let sec = sections.iter().find(|p| main.starts_with(&format!("{}/", p.trim_end_matches('/'))));
            let sec = sec.unwrap_or_else(|| panic!("{name}: {main} is in no section"));
            assert!(["exact", "prefix"].contains(&s(x, "match")), "{name}: match");
            if let Some(d) = x.get("extras_dir") {
                assert!(d.as_str().unwrap().starts_with(&format!("{}/", sec.trim_end_matches('/'))), "{name}: extras_dir outside the section");
            }
            // The film's folder (or, in a flat layout, the file itself), as a prefix of tree paths.
            let sec = sec.trim_end_matches('/');
            let rel = &main[sec.len() + 1..];
            // Sections with a grouping level (subfolders = "genre") hold films one level further down.
            let depth = 1 + usize::from(layout["sections"].as_array().unwrap().iter().any(|v| s(v, "path") == sec && v.get("subfolders").is_some()));
            let parts: Vec<&str> = rel.split('/').collect();
            let item = if parts.len() > depth { format!("{sec}/{}/", parts[..depth].join("/")) } else { main.to_string() };
            let exists = vis.iter().any(|l| l.starts_with(&item));
            match x.get("hold").and_then(|h| h.as_str()) {
                Some("already_exists") => assert!(exists, "{name}: expects already_exists but {item} is not in the tree"),
                Some(h) => panic!("{name}: unexpected hold {h}"),
                None if s(x, "kind") == "movie" => assert!(!exists, "{name}: {item} already in the tree but no hold expected"),
                None => assert!(!vis.iter().any(|l| l == main), "{name}: {main} already in the tree"),
            }
        }
        names.push(name);
    }
    assert!((8..=12).contains(&names.len()), "{} layouts, want 8 to 12", names.len());
}
