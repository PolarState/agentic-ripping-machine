//! Identify one disc image with an agent: what the disc is and, for a series, which episodes each title holds.
//!
//!   disc-ripper identify CAPTURE [--label L] [--force] [--no-record]
//!
//! The agent is whatever `[agent] command` names (an ACP agent); it gets prompts/<role>.md as its system
//! prompt and only the role's tools, served by `disc-ripper mcp-server`. Its answers land in the run folder,
//! `<runs>/identify-<capture>/`: identify.json, and episodes.json for a series, beside the full tool log,
//! images and the ACP message log.

use crate::{acp, config, ops, tools};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The role prompts, built in; DR_PROMPTS (a folder of <role>.md) overrides them for experiments.
pub fn system_prompt(role: &str) -> anyhow::Result<String> {
    let dir = &crate::config::get().paths.prompts;
    if !dir.as_os_str().is_empty() {
        let p = dir.join(format!("{role}.md"));
        return std::fs::read_to_string(&p).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()));
    }
    match role {
        "identifier" => Ok(include_str!("../prompts/identifier.md").into()),
        "reviewer" => Ok(include_str!("../prompts/reviewer.md").into()),
        "librarian" => Ok(include_str!("../prompts/librarian.md").into()),
        _ => anyhow::bail!("no prompt for role {role:?}"),
    }
}

/// The agent's environment: ours, without a Claude Code session's own variables (they must not leak into
/// the agent we start) except CLAUDE_CONFIG_DIR, plus `[agent] env`.
pub fn agent_env() -> BTreeMap<String, String> {
    let mut env = strip_claude(std::env::vars());
    env.extend(config::get().agent.env.clone());
    env
}

fn strip_claude(vars: impl Iterator<Item = (String, String)>) -> BTreeMap<String, String> {
    vars.filter(|(k, _)| !k.starts_with("CLAUDE") || k == "CLAUDE_CONFIG_DIR").collect()
}

/// The tool server command: DR_TOOL_SERVER (a JSON list; e.g. the tool server in a container on another host,
/// for development), else this same binary with `mcp-server`.
pub fn tool_server() -> anyhow::Result<Vec<String>> {
    if let Some(v) = std::env::var("DR_TOOL_SERVER").ok().filter(|v| !v.is_empty()) {
        let cmd: Vec<String> = serde_json::from_str(&v).map_err(|e| anyhow::anyhow!("DR_TOOL_SERVER: {e}"))?;
        anyhow::ensure!(!cmd.is_empty(), "DR_TOOL_SERVER is an empty list");
        return Ok(cmd);
    }
    let exe = std::env::current_exe()?;
    Ok(vec![exe.to_string_lossy().into_owned(), "mcp-server".into()])
}

/// Settings the tool server needs from our environment. MCP clients start a stdio server with only a few
/// variables of their own (PATH, HOME...) plus what session/new gives it, so where the settings come from is
/// passed on. Never secrets (TMDB_API_KEY): session/new is logged; the tool server reads keys from the config.
const TOOL_SERVER_PASS: &[&str] =
    &["DISC_RIPPER_CONFIG", "DR_IMAGES", "DR_LIBRARY", "DR_LIBRARY_OUT", "DR_RUNS", "DR_STAGING", "DR_THEDISCDB", "MAKEMKVCON", "DR_PROMPTS", "DR_OCR_MODELS", "ORT_DYLIB_PATH", "RIP_DISCDB", "RIP_DROP_TOOLS"];

pub fn tool_env(role: &str, run_dir: &Path, capture: &str, record: bool) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> =
        TOOL_SERVER_PASS.iter().filter_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()).map(|v| (k.to_string(), v))).collect();
    let rd = std::env::var("DR_TOOL_RUN_DIR").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| run_dir.to_string_lossy().into_owned());
    env.insert("RIP_RUN_DIR".into(), rd);
    env.insert("RIP_ROLE".into(), role.into());
    env.insert("RIP_CAPTURE".into(), capture.into());
    if !record {
        env.insert("RIP_NO_RECORD".into(), "1".into());
    }
    env
}

/// Run `role` on `capture` with `prompt`; returns the run record (stop reason, text, tool calls, cost) and writes run.<role>.json.
pub fn run_agent(role: &str, run_dir: &Path, capture: &str, prompt: &str, record: bool) -> anyhow::Result<Value> {
    let a = &config::get().agent;
    let system = system_prompt(role)?;
    std::fs::create_dir_all(run_dir)?;
    std::fs::write(run_dir.join(format!("prompt.{role}.txt")), format!("=== SYSTEM ===\n{system}\n=== USER ===\n{prompt}\n"))?;
    let server = tool_server()?;
    let tenv = tool_env(role, run_dir, capture, record);
    let env = agent_env();
    let spec = acp::RunSpec {
        command: &a.command,
        env: &env,
        run_dir,
        role,
        system_prompt: &system,
        prompt,
        tool_server: &server,
        tool_env: &tenv,
        model: if role == "reviewer" && !a.reviewer_model.is_empty() { &a.reviewer_model } else { &a.model },
        timeout: Duration::from_secs(if a.timeout_s == 0 { 3600 } else { a.timeout_s }),
    };
    let res = acp::run(&spec)?;
    std::fs::write(run_dir.join(format!("run.{role}.json")), tools::pretty(&res))?;
    Ok(res)
}

/// Identify `capture`: run the identifier in `run_dir` (default `<runs>/identify-<capture>`; an existing one
/// needs `force`, which picks a fresh timestamped folder). Writes run.json and returns that record, with
/// `run_dir`, the identifier's `identify` and `episodes` answers (null if it gave none).
pub fn identify(capture: &str, label: Option<&str>, force: bool, record: bool, run_dir: Option<&Path>) -> anyhow::Result<Value> {
    let run_dir: PathBuf = match run_dir {
        Some(d) => d.to_path_buf(),
        None => {
            let runs = std::env::var_os("DR_RUNS_LOCAL").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| config::get().paths.runs.clone());
            let d = runs.join(format!("identify-{capture}"));
            if d.exists() {
                anyhow::ensure!(force, "{} exists; --force to run again", d.display());
                runs.join(format!("identify-{capture}-{}", chrono::Local::now().format("%Y%m%d-%H%M%S")))
            } else {
                d
            }
        }
    };
    std::fs::create_dir_all(&run_dir)?;
    let label = match label {
        Some(l) => l.to_string(),
        None => ops::summary(capture)
            .get("label")
            .and_then(Value::as_str)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .unwrap_or_else(|| default_label(capture)),
    };
    // The image may live where the tool server runs (development): then it reads as a DVD here.
    let kind = match ops::image(capture) {
        Ok(p) if p.is_dir() => "Blu-ray",
        _ => "DVD",
    };
    let prompt = format!("Identify the {kind} imaged as disc image `{capture}` (disc label `{label}`). Start with disc_titles.");
    let res = run_agent("identifier", &run_dir, capture, &prompt, record)?;
    let mut rec = serde_json::Map::new();
    rec.insert("capture".into(), json!(capture));
    rec.insert("label".into(), json!(label));
    if let Value::Object(r) = res {
        rec.extend(r);
    }
    for (key, file) in [("identify", "identify.json"), ("episodes", "episodes.json")] {
        let v = std::fs::read_to_string(run_dir.join(file)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
        rec.insert(key.into(), v);
    }
    let mut rec = Value::Object(rec);
    std::fs::write(run_dir.join("run.json"), tools::pretty(&rec))?;
    rec["run_dir"] = json!(run_dir.to_string_lossy());
    Ok(rec)
}

/// The identifier's revision, stamped into identify.json (`identifier_revision`). Raise it when the identifier
/// (prompt, tools, answer checks) changes so that earlier answers should not be trusted: `process` then runs
/// the identifier again on a capture whose identify.json carries a lower one. A record without the stamp
/// (written before it existed) is not judged by it.
pub const IDENTIFIER_REVISION: u64 = 1;

/// The tools that read the disc image; a run with none of them succeeding never saw the disc.
const DISC_TOOLS: &[&str] = &["disc_titles", "menus", "chapters", "scan", "title_text", "speech"];

/// The reviewer's files in a run folder: its verdict (written once per run, see tools.rs `approve`), the tool
/// and ACP logs, the prompt and the run record.
pub const REVIEWER_FILES: &[&str] =
    &["review.reviewer.json", "tool_calls.reviewer.jsonl", "acp.reviewer.jsonl", "run.reviewer.json", "prompt.reviewer.txt"];

/// The identifier's files in a run folder: its answers, the tool and ACP logs, the prompt and the run record.
/// The shared images/ folder and the rip (rip.json) stay.
const IDENTIFIER_FILES: &[&str] = &[
    "identify.json",
    "episodes.json",
    "review.identifier.json",
    "episodes.identifier.json",
    "episodes.refused.json",
    "tool_calls.identifier.jsonl",
    "acp.identifier.jsonl",
    "run.identifier.json",
    "prompt.identifier.txt",
    "run.json",
];

/// The tool error for a capture whose image is not there (ops::capture_dir, ops::image).
fn image_missing(err: &str) -> bool {
    err.contains("no disc image") || err.contains("has no disc.iso or decrypted titles yet")
}

/// Why the identify.json in `run_dir` must not be used again, or None if it may. `image` is the disc image's
/// own file (see `image_file`), None when it is not readable here. Not reused: an identification made while
/// the image could not be read (a disc tool failed because the image was missing and none succeeded: the
/// answer came from the label alone), one older than the image (captured or decrypted again since), and one
/// stamped with an older `identifier_revision`.
pub fn stale(run_dir: &Path, image: Option<&Path>) -> Option<String> {
    let f = run_dir.join("identify.json");
    let ident: Value = serde_json::from_str(&std::fs::read_to_string(&f).ok()?).unwrap_or(Value::Null);
    if let Some(rev) = ident.get("identifier_revision").and_then(Value::as_u64)
        && rev < IDENTIFIER_REVISION
    {
        return Some(format!("it was made by identifier revision {rev}, older than {IDENTIFIER_REVISION}"));
    }
    if let Ok(log) = std::fs::read_to_string(run_dir.join("tool_calls.identifier.jsonl")) {
        let (mut missing, mut seen) = (0, false);
        for c in log.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
            if !c.get("tool").and_then(Value::as_str).is_some_and(|t| DISC_TOOLS.contains(&t)) {
                continue;
            }
            if c.get("ok") == Some(&json!(true)) {
                seen = true;
            } else if c.get("error").and_then(Value::as_str).is_some_and(image_missing) {
                missing += 1;
            }
        }
        if missing > 0 && !seen {
            return Some(format!("the identifier never read the disc: {missing} disc tool call(s) failed because the image was missing"));
        }
    }
    if let Some(img) = image {
        let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
        if let (Some(i), Some(m)) = (mtime(&f), mtime(img))
            && i < m
        {
            return Some(format!("it is older than the disc image ({})", img.display()));
        }
    }
    None
}

/// The file whose modification time says when capture `capture`'s image was last written: disc.iso (DVD),
/// titles/index.json (Blu-ray, written last by the decrypt) or the older backup/ folder. None if the image is
/// not here (it may live where the tool server runs).
pub fn image_file(capture: &str) -> Option<PathBuf> {
    let d = ops::capture_dir(capture).ok()?;
    [d.join("disc.iso"), d.join("titles/index.json"), d.join("backup")].into_iter().find(|p| p.exists())
}

/// Move the identifier's files out of `run_dir` into `run_dir/stale-identify-<time>/` with `why` in reason.txt,
/// so the identifier can run there again (it answers once per folder). Everything made from that identification
/// goes with them: the reviewer's files (its verdict would otherwise stand for the new plan, and `approve`
/// refuses a second verdict), filing.json and result.json. Returns the folder, or None if there was nothing to
/// move.
pub fn set_aside(run_dir: &Path, why: &str) -> anyhow::Result<Option<PathBuf>> {
    let files: Vec<&str> = IDENTIFIER_FILES.iter().chain(REVIEWER_FILES).chain(&["filing.json", "result.json"]).copied().collect();
    move_aside(run_dir, "stale-identify", &files, why)
}

/// Move those of `files` present in `run_dir` into a new `run_dir/<prefix>-<time>/` with `why` in reason.txt.
/// Returns the folder, or None if none was present.
pub fn move_aside(run_dir: &Path, prefix: &str, files: &[&str], why: &str) -> anyhow::Result<Option<PathBuf>> {
    let present: Vec<&str> = files.iter().copied().filter(|f| run_dir.join(f).exists()).collect();
    if present.is_empty() {
        return Ok(None);
    }
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
    let mut dst = run_dir.join(format!("{prefix}-{stamp}"));
    let mut n = 1;
    while dst.exists() {
        n += 1;
        dst = run_dir.join(format!("{prefix}-{stamp}-{n}"));
    }
    std::fs::create_dir_all(&dst)?;
    std::fs::write(dst.join("reason.txt"), format!("{why}\n"))?;
    for f in present {
        std::fs::rename(run_dir.join(f), dst.join(f))?;
    }
    Ok(Some(dst))
}

/// A capture folder is <label>-<date>-<time>.
fn default_label(capture: &str) -> String {
    let parts: Vec<&str> = capture.rsplitn(3, '-').collect();
    parts.last().copied().unwrap_or(capture).to_string()
}

pub fn cli(args: &[String]) -> anyhow::Result<()> {
    let usage = "usage: disc-ripper identify CAPTURE [--label L] [--force] [--no-record]";
    let (mut capture, mut label, mut force, mut record) = (None, None, false, true);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--label" => label = Some(it.next().ok_or_else(|| anyhow::anyhow!("--label needs a value; {usage}"))?.clone()),
            "--force" => force = true,
            "--no-record" => record = false,
            s if s.starts_with("--") => anyhow::bail!("unknown option {s}; {usage}"),
            s if capture.is_none() => capture = Some(s.to_string()),
            _ => anyhow::bail!("{usage}"),
        }
    }
    let capture = capture.ok_or_else(|| anyhow::anyhow!("{usage}"))?;
    let rec = identify(&capture, label.as_deref(), force, record, None)?;
    println!("{}", rec["run_dir"].as_str().unwrap_or(""));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_vars_are_stripped() {
        let vars = [("CLAUDECODE", "1"), ("CLAUDE_CODE_ENTRYPOINT", "cli"), ("CLAUDE_CONFIG_DIR", "/c"), ("PATH", "/bin"), ("MY_CLAUDE", "x")];
        let env = strip_claude(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        assert_eq!(env.keys().collect::<Vec<_>>(), ["CLAUDE_CONFIG_DIR", "MY_CLAUDE", "PATH"]);
    }

    #[test]
    fn labels_and_prompts() {
        assert_eq!(default_label("PRINCESS_BRIDE_CE-20261211-2103"), "PRINCESS_BRIDE_CE");
        assert_eq!(default_label("A-B-20261211-2103"), "A-B");
        assert_eq!(default_label("plain"), "plain");
        assert!(system_prompt("identifier").unwrap().len() > 100);
        assert!(system_prompt("reviewer").is_ok());
        assert!(system_prompt("x").is_err());
    }

    #[test]
    fn tool_env_has_the_run() {
        let e = tool_env("identifier", Path::new("/r"), "CAP", false);
        assert_eq!(e["RIP_ROLE"], "identifier");
        assert_eq!(e["RIP_CAPTURE"], "CAP");
        assert_eq!(e["RIP_NO_RECORD"], "1");
        assert!(!e.contains_key("TMDB_API_KEY"));
        assert!(!tool_env("identifier", Path::new("/r"), "CAP", true).contains_key("RIP_NO_RECORD"));
    }

    fn write(d: &Path, f: &str, t: &str) {
        std::fs::write(d.join(f), t).unwrap();
    }

    fn set_mtime(p: &Path, secs_ago: u64) {
        let t = std::time::SystemTime::now() - Duration::from_secs(secs_ago);
        std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
    }

    /// AFRO_SAMURAI-20261219-0700 (2026-12-19): the image was off the disk while the identifier ran; every
    /// disc tool was refused, and it answered kind=unknown from the label alone.
    #[test]
    fn an_identification_without_the_image_is_stale() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        assert_eq!(stale(r, None), None, "no identify.json: nothing to judge");
        write(r, "identify.json", r#"{"kind": "unknown", "confidence": 0.3, "notes": "re-run once the image is in /data/images"}"#);
        let refused = r#"{"seq":1,"tool":"disc_titles","args":{"capture":"AFRO"},"ok":false,"error":"Refused: no disc image \"AFRO\" under /data/images"}
{"seq":2,"tool":"scan","args":{"capture":"AFRO","title":1},"ok":false,"error":"Refused: no disc image \"AFRO\" under /data/images"}
{"seq":3,"tool":"tmdb_search","args":{"query":"Afro Samurai"},"ok":true,"result":{}}
{"seq":4,"tool":"identify","args":{"kind":"unknown"},"ok":true,"result":{}}
"#;
        write(r, "tool_calls.identifier.jsonl", refused);
        let why = stale(r, None).expect("stale");
        assert!(why.contains("2 disc tool call(s)"), "{why}");
        // One disc tool that worked means the agent saw the disc.
        write(r, "tool_calls.identifier.jsonl", &format!("{refused}{}\n", r#"{"seq":5,"tool":"disc_titles","args":{"capture":"AFRO"},"ok":true,"result":{}}"#));
        assert_eq!(stale(r, None), None);
        // Other tool errors are not a missing image.
        write(r, "tool_calls.identifier.jsonl", r#"{"seq":1,"tool":"scan","ok":false,"error":"Error: ffmpeg failed"}"#);
        assert_eq!(stale(r, None), None);
        write(r, "tool_calls.identifier.jsonl", r#"{"seq":1,"tool":"disc_titles","ok":false,"error":"Refused: \"X\" has no disc.iso or decrypted titles yet"}"#);
        assert!(stale(r, None).is_some());
    }

    #[test]
    fn an_identification_older_than_the_image_or_identifier_is_stale() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(r, "identify.json", r#"{"kind": "movie"}"#);
        write(r, "disc.iso", "x");
        let (ident, iso) = (r.join("identify.json"), r.join("disc.iso"));
        set_mtime(&iso, 3600);
        set_mtime(&ident, 60);
        assert_eq!(stale(r, Some(&iso)), None);
        set_mtime(&ident, 7200);
        assert!(stale(r, Some(&iso)).unwrap().contains("older than the disc image"));
        assert_eq!(stale(r, None), None, "an image not readable here is not compared");
        set_mtime(&ident, 60);
        write(r, "identify.json", &format!(r#"{{"kind": "movie", "identifier_revision": {}}}"#, IDENTIFIER_REVISION));
        assert_eq!(stale(r, Some(&iso)), None);
        write(r, "identify.json", &format!(r#"{{"kind": "movie", "identifier_revision": {}}}"#, IDENTIFIER_REVISION - 1));
        assert!(stale(r, None).unwrap().contains("identifier revision"));
    }

    #[test]
    fn set_aside_moves_the_identification_and_what_was_made_from_it() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        assert_eq!(set_aside(r, "why").unwrap(), None);
        let moved = [
            "identify.json",
            "review.identifier.json",
            "tool_calls.identifier.jsonl",
            "review.reviewer.json",
            "run.reviewer.json",
            "tool_calls.reviewer.jsonl",
            "filing.json",
            "result.json",
        ];
        for f in moved.iter().chain(&["rip.json"]) {
            write(r, f, "{}");
        }
        std::fs::create_dir(r.join("images")).unwrap();
        let old = set_aside(r, "the image was missing").unwrap().unwrap();
        assert!(old.file_name().unwrap().to_string_lossy().starts_with("stale-identify-"));
        assert_eq!(std::fs::read_to_string(old.join("reason.txt")).unwrap(), "the image was missing\n");
        for f in moved {
            assert!(old.join(f).exists() && !r.join(f).exists(), "{f}");
        }
        // LIFE_D1-20261220-0722: an old rejection left behind refused the new reviewer's approval.
        assert!(!r.join("review.reviewer.json").exists());
        assert!(r.join("rip.json").exists() && r.join("images").is_dir());
        write(r, "identify.json", "{}");
        let again = set_aside(r, "again").unwrap().unwrap();
        assert_ne!(again, old);
    }
}
