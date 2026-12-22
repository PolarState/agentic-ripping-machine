//! Settings: one TOML file (DISC_RIPPER_CONFIG, default /config/disc-ripper.toml), then the environment.
//! An environment variable overrides the file: DR_IMAGES, DR_LIBRARY, DR_LIBRARY_OUT, DR_RUNS, DR_STAGING,
//! DR_THEDISCDB, DR_PROMPTS, DR_OCR_MODELS, ORT_DYLIB_PATH, MAKEMKVCON, DR_AGENT_COMMAND (a JSON list),
//! DR_AGENT_MODEL, TMDB_API_KEY. See config.example.toml and docs/settings.md.

use crate::layout::Section;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::OnceLock;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub paths: Paths,
    pub library: Library,
    pub tmdb: Tmdb,
    pub agent: Agent,
    pub tools: Tools,
    pub drives: Drives,
    pub notify: Notify,
    pub capture: Capture,
    pub filing: Filing,
    pub identify: Identify,
    pub rip: Rip,
    pub thediscdb: TheDiscDb,
    pub retention: Retention,
    /// Command hooks ([[hooks]], src/hooks.rs): run a program on events.
    pub hooks: Vec<Hook>,
}

/// One command hook. `events`: the notification event names it runs on (empty: every event except
/// hook_failed, which a hook gets only by naming it). `command`: the program and its arguments, run directly (no
/// shell); a relative program path is taken from the settings file's folder (/config). `timeout_s`: killed after
/// this long (the whole process group).
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Hook {
    pub events: Vec<String>,
    pub command: Vec<String>,
    pub timeout_s: u64,
}

impl Default for Hook {
    fn default() -> Self {
        Hook { events: vec![], command: vec![], timeout_s: 3600 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Paths {
    pub images: PathBuf,
    pub library: PathBuf,
    /// Where filing writes; empty: `library`.
    pub library_out: PathBuf,
    pub runs: PathBuf,
    /// Rips waiting to be filed.
    pub staging: PathBuf,
    /// Where a Blu-ray capture unpacks the disc before decrypting (about the disc's size, removed after); a
    /// folder <capture>.unpack is made in it. Empty: inside the image folder.
    pub scratch: PathBuf,
    pub thediscdb: PathBuf,
    /// A folder of <role>.md prompts replacing the built-in ones (env DR_PROMPTS). Empty: built in.
    pub prompts: PathBuf,
    /// The makemkvcon program (env MAKEMKVCON).
    pub makemkvcon: String,
    /// The folder with the PaddleOCR models (env DR_OCR_MODELS).
    pub ocr_models: PathBuf,
    /// The ONNX Runtime library (env ORT_DYLIB_PATH).
    pub onnxruntime: PathBuf,
    /// whisper.cpp's command-line program, for `speech` (env DR_WHISPER_CLI).
    pub whisper_cli: String,
    /// The whisper.cpp ggml model `speech` uses (env DR_WHISPER_MODEL).
    pub whisper_model: PathBuf,
}

/// The library's layout. `sections`: folders under `paths.library`, each `{ path, role }` with role movies,
/// kids_movies, tv, kids_tv or other (not a filing target); a plain name is the older form, its role taken from
/// the name and `tv_sections`. Films are filed into the first section of their role, named by `movie_pattern`;
/// episodes by `episode_pattern` (see src/layout.rs and docs/library-layout.md). `disc-ripper library setup`
/// proposes these from the library itself and writes them only once confirmed (`layout_confirmed`).
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Library {
    pub sections: Vec<SectionSpec>,
    /// Older form: which plain-name sections hold TV.
    pub tv_sections: Vec<String>,
    /// File children's films and shows into kids_movies / kids_tv (by the ratings below). False: never.
    pub kids_split: bool,
    /// Film certifications (in `tmdb.region`) that make an Animation or Family film a kids film.
    pub kids_movie_certifications: Vec<String>,
    /// TV content ratings (in `tmdb.region`) that make a show a kids show.
    pub kids_tv_ratings: Vec<String>,
    /// The folder extras go in, inside the film's or show's folder.
    pub extras_folder: String,
    pub movie_pattern: String,
    pub episode_pattern: String,
    /// When `library setup` wrote this layout (empty: the defaults or a hand-written one).
    pub layout_confirmed: String,
}

/// A section as the settings file gives it: `{ path, role }`, or a plain name (older settings).
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum SectionSpec {
    Name(String),
    Full(Section),
}

impl Library {
    /// The sections with their roles. A plain name: movies and kids_movies by name, a `tv_sections` name is
    /// kids_tv if it is "kids_tv" and tv otherwise, anything else other.
    pub fn section_list(&self) -> Vec<Section> {
        self.sections
            .iter()
            .map(|s| match s {
                SectionSpec::Full(s) => s.clone(),
                SectionSpec::Name(n) => {
                    let role = if self.tv_sections.contains(n) {
                        if n == "kids_tv" { "kids_tv" } else { "tv" }
                    } else if n == "movies" || n == "kids_movies" {
                        n.as_str()
                    } else {
                        "other"
                    };
                    Section { path: n.clone(), role: role.into(), note: String::new() }
                }
            })
            .collect()
    }

    pub fn layout(&self) -> crate::layout::Layout {
        crate::layout::Layout {
            sections: self.section_list(),
            movie_pattern: self.movie_pattern.clone(),
            episode_pattern: self.episode_pattern.clone(),
            extras_folder: self.extras_folder.clone(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Tmdb {
    pub api_key: String,
    pub api_key_file: String,
    /// Country for certifications and ratings (ISO 3166-1), e.g. "US", "GB", "DE".
    pub region: String,
    /// Language for titles and episode names (e.g. "en-US", "de-DE"); empty: TMDb's default.
    pub language: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Agent {
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub model: String,
    /// The reviewer's model; empty: `model`.
    pub reviewer_model: String,
    pub timeout_s: u64,
    /// Agent sessions (identify, review) at once in `watch`'s queue; 1 for a single local model server.
    pub concurrency: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Tools {
    pub workers: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Drives {
    pub devices: Vec<String>,
}

/// Where notifications go. `targets`: any number of [[notify.targets]]; `webhook_url` (older settings) is a
/// Discord target.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct Notify {
    pub webhook_url: String,
    pub targets: Vec<NotifyTarget>,
}

/// One notification target. `kind`: webhook (the event as JSON), discord, slack, ntfy (url = the topic URL,
/// e.g. https://ntfy.sh/my-discs), gotify (url = the server, token = an application token). `token`: ntfy access
/// token (optional) or gotify application token. `events`: which to send (capturing, capture_failed, filed, held,
/// failed); empty = all.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct NotifyTarget {
    pub kind: String,
    pub url: String,
    pub token: String,
    pub events: Vec<String>,
}

/// How hard a capture tries. ddrescue pass 1 copies everything readable, skipping stretches slower than
/// `min_read_rate`, and ends after its first full sweep once a `pass1_diminish_s` window rescues less than
/// `pass1_diminish_bytes`. Pass 2 retries what is left `retries` times, for at most `retry_minutes` (0: no
/// limit), ending likewise on its own window. `stall_s` without any change to the map: the drive has hung.
/// Blu-ray: up to `repair_rounds` rounds of re-reading what fails the disc's content hash check, each spot
/// re-read from `repair_before` sectors before to `repair_after` after.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Capture {
    pub min_read_rate: u64,
    pub pass1_diminish_s: u64,
    pub pass1_diminish_bytes: u64,
    pub retries: u32,
    pub retry_minutes: u64,
    pub pass2_diminish_s: u64,
    pub pass2_diminish_bytes: u64,
    pub stall_s: u64,
    pub repair_rounds: u32,
    pub repair_before: u64,
    pub repair_after: u64,
    /// Free space needed in `paths.images` before a capture starts, GB.
    pub min_free_gb_dvd: u64,
    pub min_free_gb_bluray: u64,
    /// Eject the disc once the capture is made.
    pub eject: bool,
    /// A disc inserted again (in any drive) continues the newest earlier capture of it that left sectors unread
    /// (same label, UUID and size; its ddrescue map is carried on) instead of starting a new one.
    pub resume: bool,
    /// Check a DVD image's NAV pack addresses after the capture and re-read what holds other sectors' data
    /// (src/navcheck.rs); while any is left the capture is not verified.
    pub nav_check: bool,
}

/// Filing. Below `min_confidence` (identity or an episode map) a plan is held; with `review` the reviewer agent
/// checks such a plan first, otherwise it waits for a person.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Filing {
    pub min_confidence: f64,
    pub review: bool,
}

/// Discs the identifier named from the disc itself but TMDb does not list (`unlisted` in its answer). Off
/// (`file_unlisted = false`): held as `not_on_tmdb`, the hold naming the agent's title. On: filed under the agent's
/// title and year when its confidence is at least `unlisted_min_confidence` (unset: `filing.min_confidence`), into
/// `unlisted_section` (a section path from `library.sections`, any role, e.g. one with role other) or, empty, the
/// movies or kids_movies section by the agent's kids call.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Identify {
    pub file_unlisted: bool,
    pub unlisted_min_confidence: Option<f64>,
    pub unlisted_section: String,
}

impl Identify {
    /// The confidence an unlisted identification needs to be filed without review.
    pub fn unlisted_threshold(&self, filing: &Filing) -> f64 {
        self.unlisted_min_confidence.unwrap_or(filing.min_confidence)
    }
}

/// Ripping: titles shorter than `min_title_s` seconds are not ripped.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Rip {
    pub min_title_s: u64,
    /// MakeMKV runs (and Blu-ray decrypts) at once in `watch`'s queue.
    pub concurrency: usize,
    /// Free space left in `paths.staging` after a rip, GB: a rip that would leave less is refused (held as
    /// `staging_space`) before it starts.
    pub min_free_gb: u64,
}

/// TheDiscDB, the community catalogue of disc pressings: look each disc up (`enabled`) and refresh the local copy
/// every `update_hours` (0: never) while `watch` runs.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TheDiscDb {
    pub enabled: bool,
    pub update_hours: u64,
}

/// When disc images are deleted or archived (src/retention.rs): never, after_filing (once the disc is filed),
/// after_days (`days` after filing), or archive (moved, verified, to `archive_to`, `days` after filing). Held,
/// failed, unfinished and damaged captures are always kept.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Retention {
    pub mode: Mode,
    /// Days after filing; unset: 7 for after_days, 0 for archive (see `days()`).
    pub days: Option<u64>,
    /// For archive: the folder images are moved into (any mounted path). Must exist: a missing folder is taken
    /// to be an unmounted share, not created.
    pub archive_to: PathBuf,
}

impl Retention {
    /// `days`, or its default for the mode.
    pub fn days(&self) -> u64 {
        self.days.unwrap_or(if self.mode == Mode::Archive { 0 } else { 7 })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Never,
    AfterFiling,
    AfterDays,
    Archive,
}

impl Default for Retention {
    fn default() -> Self {
        Retention { mode: Mode::Never, days: None, archive_to: PathBuf::new() }
    }
}

impl Default for Paths {
    fn default() -> Self {
        Paths {
            images: "/data/images".into(),
            library: "/data/library".into(),
            library_out: PathBuf::new(),
            runs: "/data/runs".into(),
            staging: "/data/staging".into(),
            scratch: PathBuf::new(),
            thediscdb: "/data/thediscdb".into(),
            prompts: PathBuf::new(),
            makemkvcon: "makemkvcon".into(),
            ocr_models: "/usr/local/share/rapidocr".into(),
            onnxruntime: "/usr/local/lib/libonnxruntime.so".into(),
            whisper_cli: "whisper-cli".into(),
            whisper_model: "/usr/local/share/whisper/ggml-base.bin".into(),
        }
    }
}

/// The Python virtualenv the earlier image (disc-ripper:dev) carried ONNX Runtime and RapidOCR's models in.
pub const LEGACY_OCR_VENV: &str = "/opt/ocr";

/// When the OCR paths are still the defaults and nothing is there, use the copies in an earlier image's
/// Python virtualenv (`venv`/lib/python3.*/site-packages/{onnxruntime/capi,rapidocr/models}), so a new binary
/// run in that image reads text without ORT_DYLIB_PATH and DR_OCR_MODELS. Paths set in the file or the
/// environment are left alone.
pub fn legacy_ocr_fallback(paths: &mut Paths, venv: &std::path::Path) {
    let d = Paths::default();
    let want_lib = paths.onnxruntime == d.onnxruntime && !paths.onnxruntime.exists();
    let want_models = paths.ocr_models == d.ocr_models && !paths.ocr_models.exists();
    if !want_lib && !want_models {
        return;
    }
    let Ok(rd) = std::fs::read_dir(venv.join("lib")) else { return };
    let mut sites: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("python3"))
        .map(|e| e.path().join("site-packages"))
        .collect();
    sites.sort();
    for site in sites.iter().rev() {
        if want_lib && paths.onnxruntime == d.onnxruntime {
            let capi = site.join("onnxruntime/capi");
            let mut libs: Vec<PathBuf> = std::fs::read_dir(&capi)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("libonnxruntime.so"))
                .map(|e| e.path())
                .collect();
            // The versioned name (libonnxruntime.so.1.32.0) is the real file; the longest name is the most specific.
            libs.sort_by_key(|p| p.as_os_str().len());
            if let Some(l) = libs.pop() {
                paths.onnxruntime = l;
            }
        }
        if want_models && paths.ocr_models == d.ocr_models {
            let m = site.join("rapidocr/models");
            if m.join(crate::media::ocr::DET_MODEL).exists() {
                paths.ocr_models = m;
            }
        }
    }
}

impl Default for Library {
    fn default() -> Self {
        Library {
            sections: ["movies", "kids_movies", "tv", "kids_tv"].map(|n| SectionSpec::Name(n.into())).to_vec(),
            tv_sections: ["tv", "kids_tv"].map(String::from).to_vec(),
            kids_split: true,
            kids_movie_certifications: ["G", "PG"].map(String::from).to_vec(),
            kids_tv_ratings: ["TV-Y", "TV-Y7", "TV-G", "TV-PG"].map(String::from).to_vec(),
            extras_folder: "extras".into(),
            movie_pattern: crate::layout::DEFAULT_MOVIE.into(),
            episode_pattern: crate::layout::DEFAULT_EPISODE.into(),
            layout_confirmed: String::new(),
        }
    }
}

impl Default for Agent {
    fn default() -> Self {
        Agent {
            command: vec!["claude-agent-acp".into()],
            env: BTreeMap::new(),
            model: String::new(),
            reviewer_model: String::new(),
            timeout_s: 3600,
            concurrency: 1,
        }
    }
}

impl Default for Tools {
    fn default() -> Self {
        Tools { workers: 2 }
    }
}

impl Default for Drives {
    fn default() -> Self {
        Drives { devices: vec!["/dev/sr0".into()] }
    }
}

impl Default for Capture {
    fn default() -> Self {
        Capture {
            min_read_rate: 500_000,
            pass1_diminish_s: 2 * 3600,
            pass1_diminish_bytes: 50_000_000,
            retries: 3,
            retry_minutes: 0,
            pass2_diminish_s: 30 * 60,
            pass2_diminish_bytes: 10_000_000,
            stall_s: 30 * 60,
            repair_rounds: 25,
            repair_before: 128,
            repair_after: 1024,
            min_free_gb_dvd: 20,
            min_free_gb_bluray: 150,
            eject: true,
            resume: true,
            nav_check: true,
        }
    }
}

impl Default for Tmdb {
    fn default() -> Self {
        Tmdb { api_key: String::new(), api_key_file: String::new(), region: "US".into(), language: String::new() }
    }
}

impl Default for Filing {
    fn default() -> Self {
        Filing { min_confidence: 0.8, review: true }
    }
}

impl Default for Rip {
    fn default() -> Self {
        Rip { min_title_s: 120, concurrency: 1, min_free_gb: 10 }
    }
}

impl Default for TheDiscDb {
    fn default() -> Self {
        TheDiscDb { enabled: true, update_hours: 24 }
    }
}

impl Config {
    pub fn load() -> anyhow::Result<Config> {
        let path = path().display().to_string();
        let mut cfg: Config = match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).map_err(|e| anyhow::anyhow!("{path}: {e}"))?,
            Err(_) => Config::default(),
        };
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        for (slot, key) in [
            (&mut cfg.paths.images, "DR_IMAGES"),
            (&mut cfg.paths.library, "DR_LIBRARY"),
            (&mut cfg.paths.library_out, "DR_LIBRARY_OUT"),
            (&mut cfg.paths.runs, "DR_RUNS"),
            (&mut cfg.paths.staging, "DR_STAGING"),
            (&mut cfg.paths.scratch, "DR_SCRATCH"),
            (&mut cfg.paths.thediscdb, "DR_THEDISCDB"),
        ] {
            if let Some(v) = env(key) {
                *slot = v.into();
            }
        }
        for (slot, key) in [
            (&mut cfg.paths.prompts, "DR_PROMPTS"),
            (&mut cfg.paths.ocr_models, "DR_OCR_MODELS"),
            (&mut cfg.paths.onnxruntime, "ORT_DYLIB_PATH"),
            (&mut cfg.paths.whisper_model, "DR_WHISPER_MODEL"),
        ] {
            if let Some(v) = env(key) {
                *slot = v.into();
            }
        }
        legacy_ocr_fallback(&mut cfg.paths, std::path::Path::new(LEGACY_OCR_VENV));
        if let Some(v) = env("MAKEMKVCON") {
            cfg.paths.makemkvcon = v;
        }
        if let Some(v) = env("DR_WHISPER_CLI") {
            cfg.paths.whisper_cli = v;
        }
        if let Some(v) = env("DR_AGENT_COMMAND") {
            cfg.agent.command = serde_json::from_str(&v).map_err(|e| anyhow::anyhow!("DR_AGENT_COMMAND: {e}"))?;
        }
        if let Some(v) = env("DR_AGENT_MODEL") {
            cfg.agent.model = v;
        }
        Ok(cfg)
    }

    /// Where filing writes.
    pub fn library_out(&self) -> &PathBuf {
        if self.paths.library_out.as_os_str().is_empty() { &self.paths.library } else { &self.paths.library_out }
    }

    pub fn tmdb_key(&self) -> String {
        if let Ok(k) = std::env::var("TMDB_API_KEY")
            && !k.is_empty() {
            return k;
        }
        if !self.tmdb.api_key.is_empty() {
            return self.tmdb.api_key.clone();
        }
        if !self.tmdb.api_key_file.is_empty() {
            return std::fs::read_to_string(&self.tmdb.api_key_file).map(|s| s.trim().to_string()).unwrap_or_default();
        }
        String::new()
    }
}

/// What is wrong with the settings, beyond what loading them checks: each [[hooks]] (src/hooks.rs: the program
/// exists and is executable, event names), the notify targets' kinds and event names, retention's archive_to.
pub fn problems(cfg: &Config) -> Vec<String> {
    let mut out = Vec::new();
    let dir = crate::hooks::config_dir();
    for (i, h) in cfg.hooks.iter().enumerate() {
        out.extend(crate::hooks::check(h, i + 1, &dir));
    }
    let names = crate::notify::Kind::NAMES;
    for (i, t) in cfg.notify.targets.iter().enumerate() {
        let name = format!("notify.targets[{}]", i + 1);
        if !["webhook", "discord", "slack", "ntfy", "gotify"].contains(&t.kind.as_str()) {
            out.push(format!("{name}: unknown kind {:?} (webhook, discord, slack, ntfy, gotify)", t.kind));
        }
        if t.url.is_empty() {
            out.push(format!("{name}: `url` is empty"));
        }
        for e in t.events.iter().filter(|e| !names.contains(&e.as_str())) {
            out.push(format!("{name}: unknown event {e:?} (one of {})", names.join(", ")));
        }
    }
    if cfg.retention.mode == Mode::Archive && !cfg.retention.archive_to.is_dir() {
        out.push(format!("retention.archive_to: {} is not a folder (mode archive)", cfg.retention.archive_to.display()));
    }
    out
}

/// `disc-ripper config check`: load the settings and list what is wrong (exit 1 if anything is).
pub fn cli(args: &[String]) -> anyhow::Result<()> {
    if args.first().map(String::as_str) != Some("check") || args.len() > 1 {
        anyhow::bail!("usage: disc-ripper config check");
    }
    let cfg = get();
    let p = problems(cfg);
    println!("settings: {}{}", path().display(), if path().exists() { "" } else { " (not there: the defaults)" });
    println!("hooks: {}", cfg.hooks.len());
    if p.is_empty() {
        println!("ok");
        return Ok(());
    }
    for x in &p {
        println!("problem: {x}");
    }
    anyhow::bail!("{} problem(s) in the settings", p.len())
}

/// The settings file's path (DISC_RIPPER_CONFIG, default /config/disc-ripper.toml).
pub fn path() -> PathBuf {
    std::env::var("DISC_RIPPER_CONFIG").unwrap_or_else(|_| "/config/disc-ripper.toml".into()).into()
}

static CONFIG: OnceLock<Config> = OnceLock::new();

/// The settings, loaded once. Exits on a malformed file.
pub fn get() -> &'static Config {
    CONFIG.get_or_init(|| Config::load().unwrap_or_else(|e| {
        eprintln!("disc-ripper: {e}");
        std::process::exit(2)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn venv(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dr-legacy-ocr-{tag}-{}", std::process::id()));
        let site = d.join("lib/python3.13/site-packages");
        std::fs::create_dir_all(site.join("onnxruntime/capi")).unwrap();
        std::fs::create_dir_all(site.join("rapidocr/models")).unwrap();
        std::fs::write(site.join("onnxruntime/capi/libonnxruntime.so.1.32.0"), b"").unwrap();
        std::fs::write(site.join("onnxruntime/capi/libonnxruntime_providers_shared.so"), b"").unwrap();
        std::fs::write(site.join("rapidocr/models").join(crate::media::ocr::DET_MODEL), b"").unwrap();
        d
    }

    #[test]
    fn legacy_ocr_fallback_finds_the_old_venv() {
        let d = venv("found");
        let site = d.join("lib/python3.13/site-packages");
        let mut p = Paths::default();
        legacy_ocr_fallback(&mut p, &d);
        if !Path::new("/usr/local/lib/libonnxruntime.so").exists() {
            assert_eq!(p.onnxruntime, site.join("onnxruntime/capi/libonnxruntime.so.1.32.0"));
        }
        if !Path::new("/usr/local/share/rapidocr").exists() {
            assert_eq!(p.ocr_models, site.join("rapidocr/models"));
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn legacy_ocr_fallback_keeps_set_paths() {
        let d = venv("kept");
        let mut p = Paths { onnxruntime: "/x/libonnxruntime.so".into(), ocr_models: "/x/models".into(), ..Paths::default() };
        legacy_ocr_fallback(&mut p, &d);
        assert_eq!(p.onnxruntime, PathBuf::from("/x/libonnxruntime.so"));
        assert_eq!(p.ocr_models, PathBuf::from("/x/models"));
        // No venv: defaults stay.
        let mut p = Paths::default();
        legacy_ocr_fallback(&mut p, &d.join("absent"));
        assert_eq!(p.onnxruntime, Paths::default().onnxruntime);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
