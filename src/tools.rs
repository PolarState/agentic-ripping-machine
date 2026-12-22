//! The agent's tools, independent of which model or agent calls them.
//!
//! Each tool is a name, a description, a JSON schema and an op in `ops` (or, for the answer tools, a check
//! and a file in the run folder). Every call is appended to `<run_dir>/tool_calls.<role>.jsonl` with
//! arguments, result, timing and the images it produced, so a run can be replayed and audited without the
//! transcript. Roles pick tools by name in [`ROLES`].
//!
//! The descriptions are prompt text: the agents' behaviour depends on their wording.

use crate::util::Refused;
use base64::Engine;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

pub const STILL_TITLE_HINT: &str = concat!(
    "No frame came back although the file has a runtime. That usually means a still-picture title ",
    "(a menu over music, a stills gallery, audio over one picture): its few frames are at the start. ",
    "Look again with `times` [0] and `ocr` before you say you could not see it."
);

/// What a tool does when called.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// An op in `ops::call`, by name.
    Op(&'static str),
    /// An answer tool, handled here.
    Answer(Answer),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Identify,
    Episodes,
    Approve,
    Layout,
}

#[derive(Debug, Clone)]
pub struct Tool {
    pub name: &'static str,
    pub description: &'static str,
    pub schema: Value,
    pub action: Action,
}

/// Which tools each role gets, in the order the agent sees them.
pub const ROLES: &[(&str, &[&str])] = &[
    (
        "reviewer",
        &["disc_titles", "menus", "chapters", "scan", "title_text", "speech", "library_list", "library_order", "tmdb_search", "tmdb_details", "tmdb_season", "approve"],
    ),
    (
        "identifier",
        &["disc_titles", "menus", "chapters", "scan", "title_text", "speech", "library_list", "library_order", "tmdb_search", "tmdb_details", "tmdb_season", "identify", "episodes"],
    ),
    ("librarian", &["library_tree", "propose_layout"]),
];

fn obj(props: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required, "additionalProperties": false})
}

/// Every tool, by name.
pub fn tools() -> &'static [Tool] {
    static TOOLS: OnceLock<Vec<Tool>> = OnceLock::new();
    TOOLS.get_or_init(build)
}

pub fn tool(name: &str) -> Option<&'static Tool> {
    tools().iter().find(|t| t.name == name)
}

fn build() -> Vec<Tool> {
    let s = json!({"type": "string"});
    let i = json!({"type": "integer"});
    let path = json!({"type": "string", "description": "Library-relative path, e.g. 'movies/Up (2009)/Up (2009).mkv'"});
    let op = |name, description, schema, op| Tool { name, description, schema, action: Action::Op(op) };
    let answer = |name, description, schema, a| Tool { name, description, schema, action: Action::Answer(a) };
    // The library's sections as the settings give them (role in brackets where the name does not say it).
    let sections = crate::config::get().library.section_list();
    let shown: Vec<String> = sections.iter().map(|x| if x.path == x.role { x.path.clone() } else { format!("{} ({})", x.path, x.role) }).collect();
    let list_desc: &'static str = Box::leak(
        format!(
            "List folders in a library section ({}), optionally only names containing `match` (case-insensitive). Use it to look for duplicates or an existing copy.",
            shown.join(", ")
        )
        .into_boxed_str(),
    );
    vec![
        op(
            "library_list",
            list_desc,
            obj(json!({"section": {"type": "string", "enum": sections.iter().map(|x| x.path.clone()).collect::<Vec<_>>()}, "match": s}), &["section"]),
            "library_list",
        ),
        op(
            "library_tree",
            concat!(
                "The library folder, or a folder in it (`path`, relative to the library; empty: the top), as a ",
                "listing `depth` levels deep (1-6, default 3): folders end in '/'. Each folder shows at most `per_dir` ",
                "entries (default 25, up to 200), then '… N more'. Read-only."
            ),
            obj(json!({
                "path": {"type": "string", "description": "Relative to the library folder, e.g. 'Movies/Kids'"},
                "depth": {"type": "integer", "minimum": 1, "maximum": 6},
                "per_dir": {"type": "integer", "minimum": 1, "maximum": 200}
            }), &[]),
            "library_tree",
        ),
        answer(
            "propose_layout",
            concat!(
                "Propose the library's layout, once, last. It is checked against the library's files: you get the ",
                "problems back once to fix them; a second call is recorded as it is. Nothing is written to the ",
                "settings until the user confirms."
            ),
            obj(
                json!({
                    "sections": {"type": "array", "items": obj(json!({
                        "path": {"type": "string", "description": "The folder, relative to the library, e.g. 'Movies/Kids'"},
                        "role": {"type": "string", "enum": crate::layout::ROLES, "description": concat!(
                            "movies, kids_movies, tv, kids_tv: where new films / shows are filed (the first section ",
                            "of each role); other: a library folder that is not a filing target (4K, anime, DVR, ",
                            "home videos, downloads)")},
                        "note": {"type": "string", "description": "What is in it, when the role does not say (e.g. '4K copies')"}
                    }), &["path", "role"])},
                    "movie_pattern": {"type": "string", "description": "How a film is named: folders and file, no extension"},
                    "episode_pattern": {"type": "string", "description": "How an episode is named: show folder, season folder, file, no extension"},
                    "extras_folder": {"type": "string", "description": "The folder in a film's or show's folder for extras of unknown type"},
                    "kids": {"type": "string", "description": "Where children's films and shows go, and how the library tells them apart"},
                    "examples": {"type": "array", "items": obj(json!({
                        "file": {"type": "string", "description": "A real file, library-relative, as library_tree showed it"},
                        "pattern": {"type": "string", "enum": ["movie", "episode"]}
                    }), &["file", "pattern"]), "description": "Two to six real files each pattern names, from different sections"},
                    "questions": {"type": "array", "items": s, "description": "What the folder cannot tell and the user must decide"},
                    "notes": s
                }),
                &["sections", "movie_pattern", "episode_pattern", "extras_folder", "examples", "notes"],
            ),
            Answer::Layout,
        ),
        op(
            "scan",
            concat!(
                "Look closer than `frames`: one contact sheet of up to 24 frames, each stamped with its time. Choose ",
                "where (`times`, or `count` frames spread over `start_s`-`end_s`; default the whole file), how big ",
                "(`width` per frame), and what part of the picture (`crop` = [x, y, w, h] fractions, e.g. ",
                "[0, 0.6, 1, 0.4] for the bottom 40% where credits and captions are). `ocr` returns the text read ",
                "in each frame; `subtitle_track` burns in that subtitle stream (0 = first) so you can read dialogue. ",
                "Times may be fractional (43.5). Each frame reports its `brightness` (0-255) and `black` (a fade, ",
                "not a dark card), so a fade to black between a logo and the story shows in the numbers. ",
                "Work coarse to fine: skim a whole title with a dozen small frames, then scan the window that ",
                "matters densely and larger. Reads a ripped file (`path`) or a disc image (`capture` + `title`, ",
                "the DVD title number from disc_titles) before anything is ripped."
            ),
            obj(
                json!({
                    "path": path,
                    "capture": {"type": "string", "description": "Disc image folder name, e.g. 'SIMPSONS_S2_D3-20261204-0336'"},
                    "title": {"type": "integer", "description": "DVD title number (disc images only)"},
                    "times": {"type": "array", "items": {"type": "number"}, "maxItems": 24},
                    "start_s": {"type": "number"}, "end_s": {"type": "number"},
                    "count": {"type": "integer", "minimum": 1, "maximum": 24},
                    "width": {"type": "integer", "minimum": 120, "maximum": 960},
                    "crop": {"type": "array", "items": {"type": "number"}, "minItems": 4, "maxItems": 4},
                    "subtitle_track": {"type": "integer", "minimum": 0},
                    "ocr": {"type": "boolean"}
                }),
                &[],
            ),
            "scan",
        ),
        op(
            "menus",
            concat!(
                "The disc's own menus (DVD disc images): every menu page as a picture with its buttons outlined ",
                "and numbered, the text read on it, and where each button goes. A button's `target` is a ",
                "`dvd_title` (the number disc_titles uses; with `chapter`, `pgc` and `length_s` where MakeMKV lists ",
                "the title's parts as entries of their own, `angle` for a multi-angle title), another `page`, a ",
                "`menu_video` (an extra kept with the menus, which MakeMKV does not rip), or `unresolved` with the ",
                "reason. `text` is what is written on the button, `text_beside` the words next to a button that is ",
                "only a marker or a thumbnail; check both against the picture. `buttons_by_title` gathers, per ",
                "title, the buttons that play it: the disc's own names for its extras and episodes. Gallery pages ",
                "(stills) are listed in short; `pages` draws the pages you name (default: the first 30). On a Blu-ray ",
                "it says what runs the menus (`menu_kind` bd-j or hdmv, and where the first playback and top menu ",
                "lead) and, for HDMV menus, each page's buttons and their targets (`dvd_title` = playlist), not drawn."
            ),
            obj(
                json!({
                    "capture": {"type": "string", "description": "Disc image folder name"},
                    "pages": {"type": "array", "items": {"type": "integer", "minimum": 1}, "description": "Draw only these pages"},
                    "width": {"type": "integer", "minimum": 240, "maximum": 960, "description": "Picture width in px (default 640)"}
                }),
                &["capture"],
            ),
            "menus",
        ),
        op(
            "speech",
            concat!(
                "Hear what is said: local speech-to-text of one stretch (`start_s`-`end_s`, up to 600 s) of a ripped ",
                "file (`path`) or a disc image title (`capture` + `title`). Returns timed segments of text. For ",
                "discs with no title cards or subtitles: characters' names, a plot point or a song heard in the ",
                "story, to check against tmdb_season's overview and guest_characters. About a minute per 5 ",
                "minutes of audio; ask for the stretch that matters, not the whole title. `language` (en, ja, ...; ",
                "default auto). Names come out approximate."
            ),
            obj(
                json!({
                    "path": path,
                    "capture": {"type": "string", "description": "Disc image folder name"},
                    "title": {"type": "integer", "description": "DVD title number (disc images only)"},
                    "start_s": {"type": "number"}, "end_s": {"type": "number"},
                    "language": {"type": "string", "description": "Whisper language code, or auto"}
                }),
                &["end_s"],
            ),
            "speech",
        ),
        op(
            "chapters",
            concat!(
                "Chapter start times (and lengths) of a ripped file (`path`) or of a DVD title in a disc image ",
                "(`capture` + `title`). When one title holds several TV episodes, each episode starts on a chapter ",
                "mark, the chapter pattern repeats once per episode, and on-screen episode cards (title cards, ",
                "mid-episode cards) sit within a few seconds of a mark: `scan` there with `times`."
            ),
            obj(
                json!({
                    "path": path,
                    "capture": {"type": "string", "description": "Disc image folder name"},
                    "title": {"type": "integer", "description": "DVD title number (disc images only)"}
                }),
                &[],
            ),
            "chapters",
        ),
        op(
            "disc_titles",
            concat!(
                "The titles on a disc image (as MakeMKV will see them when it rips): DVD title number, length in ",
                "seconds, chapters, size, the file name MakeMKV will give it, and for a multi-angle DVD title (listed ",
                "once per angle) the `angle` each entry plays. Use with `scan` to look at a disc ",
                "before it is ripped. `thediscdb` says whether TheDiscDB catalogues this exact pressing (by content ",
                "hash) and, if so, what each title is."
            ),
            obj(json!({"capture": s}), &["capture"]),
            "disc_titles",
        ),
        op(
            "tmdb_season",
            concat!(
                "Every episode of one season of a TV show (TMDb id from tmdb_search kind=tv): number, title, air ",
                "date, runtime, synopsis, director, writers, guest stars and the characters they play ",
                "(`guest_characters`). Use it to number episodes ",
                "instead of from memory, and to check credits you read with `scan`. It also lists the show's ",
                "`episode_groups` (alternative orders: DVD, production, a broadcaster's); pass `group` (a group ",
                "id) to get the season numbered in that order, each episode with its aired number as `aired_as`."
            ),
            obj(json!({"id": i, "season": i, "group": {"type": "string", "description": "Episode group id"}}), &["id", "season"]),
            "tmdb_season",
        ),
        op(
            "library_order",
            concat!(
                "Which TMDb numbering the library already uses for a show (TMDb tv id): its episode files in ",
                "tv/ and kids_tv/ compared by number and title with the default (aired) order and each episode ",
                "group. Returns the episodes the library holds per season, `library_order` (and its `group` ",
                "for tmdb_season) and `next_after_library`. Call it before numbering a series disc."
            ),
            obj(
                json!({"id": i, "show": {"type": "string", "description": "Library folder name if it differs from TMDb's show name"}}),
                &["id"],
            ),
            "library_order",
        ),
        op(
            "title_text",
            concat!(
                "Read the first three minutes of several DVD titles of a disc image with OCR (a frame a ",
                "second) and match the text against TMDb's episode titles, writers, directors and guest ",
                "stars for the show (TMDb tv id; all seasons unless `seasons`). Returns, per title, every ",
                "distinct line read with its time, and the matches with the text read. Use it first when ",
                "mapping episodes, on every title that may hold one; it takes about half a minute per title. For a ",
                "closer look at one moment, use `scan`."
            ),
            obj(
                json!({
                    "capture": s,
                    "titles": {"type": "array", "items": i, "description": "DVD title numbers, up to 12"},
                    "id": i,
                    "seasons": {"type": "array", "items": i}
                }),
                &["capture", "titles"],
            ),
            "title_text",
        ),
        op(
            "tmdb_search",
            "Search TMDb for a movie or TV show by title (optionally year). Returns ids, titles, dates.",
            obj(json!({"query": s, "year": i, "kind": {"type": "string", "enum": ["movie", "tv"]}}), &["query"]),
            "tmdb_search",
        ),
        op(
            "tmdb_details",
            "TMDb details for an id: runtime in minutes, genres, US certification, collection, alternative titles.",
            obj(json!({"id": i, "kind": {"type": "string", "enum": ["movie", "tv"]}}), &["id"]),
            "tmdb_details",
        ),
        answer(
            "identify",
            concat!(
                "Your answer: what the disc is (identifier only). Call exactly once, as soon as the identity is ",
                "settled: it is recorded at once and ripping can start. For a film that ends the run. ",
                "For a series, carry on and map the episodes, then call `episodes`."
            ),
            obj(
                json!({
                    "kind": {"type": "string", "enum": ["movie", "series", "unknown"]},
                    "title": {"type": "string", "description": "TMDb title of the film, or the show's name"},
                    "year": {"type": "integer", "description": "Film release year, or the year the show first aired"},
                    "tmdb_id": i,
                    "season": {"type": "integer", "description": "Series only: the season this disc holds"},
                    "confidence": {"type": "number", "minimum": 0, "maximum": 1},
                    "evidence": {"type": "array", "items": s, "description": "What you saw or read, where, and what it matches"},
                    "disagreements": {"type": "array", "items": obj(json!({
                        "title": {"type": "integer", "description": "DVD title number, if it concerns one title"},
                        "seen": {"type": "string", "description": "What the disc shows: the card, caption or credit, quoted, and where"},
                        "database": {"type": "string", "description": "What TMDb (or TheDiscDB) says instead"}
                    }), &["seen", "database"]), "description": concat!(
                        "Every place where what you read on the disc contradicts TMDb or TheDiscDB (an on-screen ",
                        "episode title TMDb lists under another name or not at all, a title or year on screen that ",
                        "differs). List it even when you are sure of your reading: a disagreement is always shown to ",
                        "a person before filing. Leave it out when there is none.")},
                    "extras": extras_prop(),
                    "extras_only": {"type": "boolean", "description": concat!(
                        "Film only: true when the disc holds only the film's extras, not the film (a bonus or ",
                        "special-features disc), so no title on it is filed as the film, however long. Say in ",
                        "`evidence` what shows it (the main menu offers only special features, no button plays the ",
                        "film, the longest title is a documentary or a play-all of featurettes).")},
                    "unlisted": obj(json!({
                        "searched": {"type": "array", "items": s, "description": concat!(
                            "Each search you made and what came back: tmdb_search queries (title variants, with and ",
                            "without year, kind movie and tv) and TheDiscDB's match in disc_titles")},
                        "rejected": {"type": "array", "items": obj(json!({
                            "candidate": {"type": "string", "description": "The TMDb (or TheDiscDB) entry: title, year, id"},
                            "why": {"type": "string", "description": "What on the disc rules it out (runtime, credits, year, people)"}
                        }), &["candidate", "why"]), "description": "Every near candidate and why it is not this disc"},
                        "kids": {"type": "boolean", "description": "Made for children (there is no certification to go by)"},
                        "kids_evidence": {"type": "string", "description": "What on the disc says it is or is not for children"},
                        "parts": {"type": "array", "items": obj(json!({
                            "title": {"type": "integer", "description": "DVD title number"},
                            "name": {"type": "string", "description": "The program's name as the disc's menu, case or opening names it"}
                        }), &["title", "name"]), "description": concat!(
                            "The disc's main programs when there are several (four yoga practices), in menu order; ",
                            "one program: leave it out. A title that only repeats another (same length and size) is ",
                            "not a part. Short promos and trailers go in `extras`.")}
                    }), &["searched", "rejected", "kids", "kids_evidence"]),
                    "notes": s
                }),
                &["kind", "confidence", "evidence", "notes"],
            ),
            Answer::Identify,
        ),
        answer(
            "approve",
            "Your verdict on the held filing plan (reviewer only). Call exactly once, last.",
            obj(
                json!({
                    "approve": {"type": "boolean", "description": concat!(
                        "True only if the plan, carried out exactly as written, files ",
                        "this disc correctly and you checked it yourself")},
                    "confirmed_episodes": {"type": "array", "items": i, "description": concat!(
                        "Every episode number you yourself pinned ",
                        "on screen (title card, on-screen title, credits matched to tmdb_season), in the ",
                        "plan's numbering. Inferred ones do not go here.")},
                    "synopsis_episodes": {"type": "array", "items": obj(json!({
                        "episode": {"type": "integer", "description": "Episode number, in the plan's numbering"},
                        "title": {"type": "integer", "description": "DVD title number"},
                        "seen": {"type": "string", "description": concat!(
                            "What you saw or heard in its story and where (time): a named character, place, animal, ",
                            "plot point")},
                        "synopsis": {"type": "string", "description": concat!(
                            "The phrase of tmdb_season's overview or guest_characters for that number it matches, ",
                            "and why it does not fit the episodes next to it")}
                    }), &["episode", "seen", "synopsis"]), "description": concat!(
                        "Episodes with no card or credits of their own that you settled by checking their story ",
                        "against TMDb's synopsis for that number (rule in your prompt). Not for episodes in ",
                        "confirmed_episodes. Leave it out when there is none.")},
                    "problems": {"type": "array", "items": s, "description": "What is wrong or unproven, one line each"},
                    "fixes": {"type": "array", "items": s, "description": "If not approved: what the plan should do instead"},
                    "disagreements": {"type": "array", "items": obj(json!({
                        "title": {"type": "integer", "description": "DVD title number, if it concerns one title"},
                        "seen": {"type": "string", "description": "What the disc shows: the card, caption or credit, quoted, and where"},
                        "database": {"type": "string", "description": "What TMDb (or TheDiscDB) says instead"}
                    }), &["seen", "database"]), "description": concat!(
                        "Every place where what you read on the disc contradicts TMDb or TheDiscDB (an on-screen ",
                        "episode title TMDb lists under another name or not at all, a title or year on screen that ",
                        "differs). List it even when you are sure of your reading: a disagreement is always shown to ",
                        "a person before filing. Leave it out when there is none.")},
                    "notes": s
                }),
                &["approve", "confirmed_episodes", "problems", "notes"],
            ),
            Answer::Approve,
        ),
        answer(
            "episodes",
            concat!(
                "Series only, after `identify`: which episodes each DVD title holds. Call once, last; ends the run. ",
                "`confirmed` lists the episode numbers pinned by something on screen (an episode number or title ",
                "card, an on-screen episode title, or credits naming that episode's own writer, director or guest ",
                "as tmdb_season gives them); `how` says what pinned each. Anything else is inferred (order, ",
                "count, length). Never number an episode from what you remember of its plot."
            ),
            obj(
                json!({
                    "titles": {"type": "array", "items": obj(json!({
                        "title": {"type": "integer", "description": "DVD title number"},
                        "season": i, "first": i, "last": i,
                        "numbers": {"type": "array", "items": i, "description": concat!(
                            "Every episode number in this title, in play order, in the map's `order` ",
                            "(needed when they are not one consecutive run first..last)")},
                        "starts_s": {"type": "array", "items": {"type": "number"}, "description":
                            "Where each episode starts in the title, seconds (several episodes in one title)"},
                        "start_chapters": {"type": "array", "items": i, "description":
                            "The chapter number (1 = first) each episode starts on, from `chapters`"},
                        "confirmed": {"type": "array", "items": i},
                        "how": {"type": "array", "items": s, "description": "One line per confirmed episode: what you read, where"},
                        "confidence": {"type": "number", "minimum": 0, "maximum": 1}
                    }), &["title", "season", "first", "last", "confirmed", "how", "confidence"])},
                    "disagreements": {"type": "array", "items": obj(json!({
                        "title": {"type": "integer", "description": "DVD title number, if it concerns one title"},
                        "seen": {"type": "string", "description": "What the disc shows: the card, caption or credit, quoted, and where"},
                        "database": {"type": "string", "description": "What TMDb (or TheDiscDB) says instead"}
                    }), &["seen", "database"]), "description": concat!(
                        "Every place where what you read on the disc contradicts TMDb or TheDiscDB (an on-screen ",
                        "episode title TMDb lists under another name or not at all, a title or year on screen that ",
                        "differs). List it even when you are sure of your reading: a disagreement is always shown to ",
                        "a person before filing. Leave it out when there is none.")},
                    "extras": extras_prop(),
                    "order": {"type": "string", "description": concat!(
                        "Which numbering the episode numbers follow: 'aired' (TMDb's ",
                        "default) or the episode group, as tmdb_season's `order` gives it, e.g. 'Blu-ray Order (DVD ",
                        "order, group 606a…)'")},
                    "notes": s
                }),
                &["titles", "notes"],
            ),
            Answer::Episodes,
        ),
    ]
}

/// The `extras` property of the identifier's answers: names for the titles that are neither the film nor an episode.
fn extras_prop() -> Value {
    let item = obj(
        json!({
            "title": {"type": "integer", "description": "DVD title number"},
            "name": {"type": "string", "description": "What the extra is, as the disc's menu or its own opening names it, e.g. 'Making of The Clone Wars'"},
            "makemkv_index": {"type": "integer", "description": concat!(
                "When disc_titles lists several entries for this DVD title (its parts, or one per angle): the ",
                "entry's makemkv_index, so each part gets its own name. Leave it out to name every entry of the title.")}
        }),
        &["title", "name"],
    );
    json!({"type": "array", "items": item, "description": concat!(
        "Optional: names for extras (titles that are neither the film nor an episode) you saw named on the disc, ",
        "best as its menu names them (`menus`). They become the extras' file names; an extra left out is named ",
        "after the disc and its title number.")})
}

/// A role's tools. RIP_DROP_TOOLS (comma-separated, experiments only) takes some away.
pub fn role_tools(role: &str, drop: &HashSet<String>) -> Vec<&'static str> {
    ROLES
        .iter()
        .find(|(r, _)| *r == role)
        .map(|(_, names)| names.iter().copied().filter(|n| !drop.contains(*n) && (*n != "speech" || speech_installed())).collect())
        .unwrap_or_default()
}

/// `speech` is offered only where its whisper model is (an image built before it, or without it, lacks one).
fn speech_installed() -> bool {
    crate::config::get().paths.whisper_model.is_file()
}

/// The tool layer underneath: `ops::call` and `discdb::lookup`, or fakes in tests.
pub struct Backend {
    pub call: fn(&str, &Value) -> anyhow::Result<Value>,
    pub discdb: fn(&str) -> Option<Value>,
}

impl Default for Backend {
    fn default() -> Self {
        Backend { call: crate::ops::call, discdb: crate::discdb::lookup }
    }
}

/// What the runner reads from its environment, read once.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    /// RIP_CAPTURE: the disc image this run is about.
    pub capture: Option<String>,
    /// Not RIP_NO_RECORD=1: write identify.json / episodes.json.
    pub record: bool,
    /// Not RIP_DISCDB=0: add the TheDiscDB lookup to disc_titles.
    pub discdb: bool,
    /// RIP_DROP_TOOLS.
    pub drop: HashSet<String>,
}

impl Settings {
    pub fn from_env() -> Settings {
        let var = |k: &str| std::env::var(k).ok();
        Settings {
            capture: var("RIP_CAPTURE").filter(|v| !v.is_empty()),
            record: var("RIP_NO_RECORD").as_deref() != Some("1"),
            discdb: var("RIP_DISCDB").as_deref() != Some("0") && crate::config::get().thediscdb.enabled,
            drop: var("RIP_DROP_TOOLS").unwrap_or_default().split(',').filter(|s| !s.is_empty()).map(String::from).collect(),
        }
    }
}

/// One MCP content part: text, or an image.
pub type Part = Value;

fn text(t: impl Into<String>) -> Part {
    json!({"type": "text", "text": t.into()})
}

fn image(b64: &str) -> Part {
    json!({"type": "image", "data": b64, "mimeType": "image/jpeg"})
}

/// UTC time to the second with a Z, as the run folders have it: 2026-12-17T17:07:53Z.
pub fn utc_z() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// JSON as the run folders have it: one-space indent.
pub fn pretty(v: &Value) -> String {
    let mut buf = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, serde_json::ser::PrettyFormatter::with_indent(b" "));
    serde::Serialize::serialize(v, &mut ser).expect("JSON value serializes");
    String::from_utf8(buf).expect("serde_json writes UTF-8")
}

/// An integer from a number or a numeric string ("29": disc_titles gives chapters as text).
fn int(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn float(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn ints(v: Option<&Value>) -> Vec<i64> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(|x| int(Some(x))).collect()).unwrap_or_default()
}

/// A map entry's episode numbers: `numbers`, or first..=last.
fn episode_numbers(t: &Value) -> Vec<i64> {
    let given = ints(t.get("numbers"));
    if !given.is_empty() {
        return given;
    }
    let first = int(t.get("first")).unwrap_or(0);
    let last = int(t.get("last")).unwrap_or(0);
    (first..=last).collect()
}

fn titles_of(args: &Value) -> Vec<Value> {
    args.get("titles").and_then(Value::as_array).cloned().unwrap_or_default()
}

/// Python-style rendering of a JSON value inside a message (strings bare, the rest as JSON).
fn show(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".into(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

pub const SNAP_WARN_S: f64 = 30.0;

/// Nearest chapter mark (1-based chapter number) for each episode start, and how far it is.
pub fn snap(starts: &[f64], marks: &[f64]) -> Vec<Value> {
    starts
        .iter()
        .filter_map(|&t| {
            let (i, m) = marks.iter().enumerate().min_by(|a, b| (a.1 - t).abs().total_cmp(&(b.1 - t).abs()))?;
            let off = ((m - t).abs() * 10.0).round() / 10.0;
            Some(json!({"start_s": t, "chapter": i + 1, "chapter_s": m, "off_s": off}))
        })
        .collect()
}

/// Executes tool calls for one agent run and logs every one of them.
pub struct Runner {
    pub run_dir: PathBuf,
    pub role: String,
    pub settings: Settings,
    backend: Backend,
    log: PathBuf,
    seq: usize,
}

/// What a call produced: content parts for the agent, and what goes into the log.
type Outcome = (Vec<Part>, Value);

impl Runner {
    /// A runner over the real ops, configured from the environment (RIP_CAPTURE, RIP_NO_RECORD, ...).
    pub fn new(run_dir: &Path, role: &str) -> anyhow::Result<Runner> {
        Runner::with(run_dir, role, Settings::from_env(), Backend::default())
    }

    pub fn with(run_dir: &Path, role: &str, settings: Settings, backend: Backend) -> anyhow::Result<Runner> {
        fs::create_dir_all(run_dir.join("images"))?;
        let log = run_dir.join(format!("tool_calls.{role}.jsonl"));
        let seq = fs::read_to_string(&log).map(|s| s.lines().count()).unwrap_or(0);
        Ok(Runner { run_dir: run_dir.to_path_buf(), role: role.into(), settings, backend, log, seq })
    }

    /// The role's tools as MCP tool definitions.
    pub fn definitions(&self) -> Vec<Value> {
        role_tools(&self.role, &self.settings.drop)
            .into_iter()
            .filter_map(tool)
            .map(|t| json!({"name": t.name, "description": t.description, "inputSchema": t.schema}))
            .collect()
    }

    /// One call. Returns (content parts, is_error); the agent sees an error's message and can recover.
    pub fn call(&mut self, name: &str, args: &Value) -> (Vec<Part>, bool) {
        self.seq += 1;
        let t0 = Instant::now();
        let mut entry = Map::new();
        entry.insert("seq".into(), json!(self.seq));
        entry.insert("time".into(), json!(utc_z()));
        entry.insert("role".into(), json!(self.role));
        entry.insert("tool".into(), json!(name));
        entry.insert("args".into(), args.clone());
        let res = self.dispatch(name, args);
        let out = match res {
            Ok((parts, logged)) => {
                entry.insert("ok".into(), json!(true));
                entry.insert("result".into(), logged);
                (parts, false)
            }
            Err(e) => {
                let kind = if e.is::<Refused>() { "Refused" } else { "Error" };
                entry.insert("ok".into(), json!(false));
                entry.insert("error".into(), json!(format!("{kind}: {e:#}")));
                (vec![text(format!("ERROR: {e:#}"))], true)
            }
        };
        entry.insert("seconds".into(), json!((t0.elapsed().as_secs_f64() * 100.0).round() / 100.0));
        if let Err(e) = append_line(&self.log, &Value::Object(entry)) {
            eprintln!("tool server: {}: {e}", self.log.display());
        }
        out
    }

    fn dispatch(&mut self, name: &str, args: &Value) -> anyhow::Result<Outcome> {
        if !role_tools(&self.role, &self.settings.drop).contains(&name) {
            anyhow::bail!("tool {name:?} is not available to {}", self.role);
        }
        let spec = tool(name).ok_or_else(|| anyhow::anyhow!("unknown tool {name:?}"))?;
        match spec.action {
            Action::Op(op) => {
                let mut payload = if args.is_object() { args.clone() } else { json!({}) };
                if name == "library_order"
                    && let Some(c) = &self.settings.capture {
                    payload["capture"] = json!(c); // the library as it was when this disc was imaged
                }
                let mut result = (self.backend.call)(op, &payload)?;
                if name == "disc_titles" && self.settings.discdb {
                    let hit = result.get("content_hash").and_then(Value::as_str).and_then(self.backend.discdb);
                    if let Some(o) = result.as_object_mut() {
                        o.insert("thediscdb".into(), hit.unwrap_or(Value::Null));
                    }
                }
                self.render(name, result)
            }
            Action::Answer(Answer::Approve) => {
                let f = self.run_dir.join("review.reviewer.json");
                if f.exists() {
                    anyhow::bail!("`approve` was already called; the run is over, stop now");
                }
                fs::write(&f, pretty(args))?;
                Ok((vec![text("Recorded. The run is over: stop here.")], args.clone()))
            }
            Action::Answer(Answer::Layout) => self.layout_answer(args),
            Action::Answer(a) => self.identifier_answer(a, args.clone()),
        }
    }

    /// propose_layout: checked against the library (`layout::review_answer`); refused once with the issues,
    /// then written to layout.librarian.json with the check.
    fn layout_answer(&self, args: &Value) -> anyhow::Result<Outcome> {
        let f = self.run_dir.join("layout.librarian.json");
        if f.exists() {
            anyhow::bail!("`propose_layout` was already called; the run is over, stop now");
        }
        if !args.is_object() {
            anyhow::bail!("arguments must be an object");
        }
        let (check, issues) = crate::layout::review_answer(args, &crate::config::get().paths.library);
        let tried = self.run_dir.join("layout.refused.json");
        if !issues.is_empty() && !tried.exists() {
            fs::write(&tried, pretty(&json!({"answer": args, "check": check, "issues": issues})))?;
            anyhow::bail!("not recorded, fix and call `propose_layout` again (or call it unchanged if the library really is so): {}", issues.join("; "));
        }
        let mut rec = args.clone();
        rec["check"] = check;
        rec["issues"] = json!(issues);
        fs::write(&f, pretty(&rec))?;
        Ok((vec![text("Recorded. The run is over: stop here.")], rec))
    }

    /// identify: write review.identifier.json and record identify.json at once (ripping waits on it);
    /// episodes: write episodes.identifier.json and record episodes.json. Recording needs RIP_CAPTURE and is
    /// skipped with RIP_NO_RECORD=1 (dry runs).
    fn identifier_answer(&self, kind: Answer, mut args: Value) -> anyhow::Result<Outcome> {
        let episodes = kind == Answer::Episodes;
        let (word, fname) = if episodes { ("episodes", "episodes.identifier.json") } else { ("identify", "review.identifier.json") };
        if self.run_dir.join(fname).exists() {
            anyhow::bail!("`{word}` was already called; call it once");
        }
        if episodes && !self.run_dir.join("review.identifier.json").exists() {
            anyhow::bail!("call `identify` first");
        }
        if !args.is_object() {
            anyhow::bail!("arguments must be an object");
        }
        let answer_kind = args.get("kind").and_then(Value::as_str).unwrap_or("").to_string();
        let unlisted = args.get("unlisted").is_some_and(Value::is_object);
        if !episodes && unlisted && truthy(args.get("tmdb_id")) {
            anyhow::bail!("not recorded: `unlisted` is for a disc TMDb does not list; give either `tmdb_id` or `unlisted`, not both");
        }
        if !episodes && unlisted && matches!(answer_kind.as_str(), "movie" | "series") && !truthy(args.get("title")) {
            anyhow::bail!("not recorded: an unlisted answer needs `title` (and `year`), as the disc names it");
        }
        let named = truthy(args.get("title")) && truthy(args.get("tmdb_id"));
        if !episodes && !unlisted && matches!(answer_kind.as_str(), "movie" | "series") && !named {
            // Five Qwen answers (2026-12-14) were a film with notes but no title or id: nothing the ripper could use.
            anyhow::bail!(
                "not recorded: a movie or series answer needs `title` and `tmdb_id` (from tmdb_search), or, for a disc TMDb does not list, `title`, `year` and `unlisted`; call `identify` again with them"
            );
        }
        if episodes {
            // 0.8+ means safe to file unattended, which needs the first and last episodes read off the
            // picture (card, on-screen title or credits), not counted forward from a neighbour.
            if let Some(ts) = args.get_mut("titles").and_then(Value::as_array_mut) {
                for t in ts.iter_mut().filter(|t| t.is_object()) {
                    let c: HashSet<i64> = ints(t.get("confirmed")).into_iter().collect();
                    let conf = float(t.get("confidence")).unwrap_or(0.0);
                    let ends = [int(t.get("first")), int(t.get("last"))];
                    if conf >= 0.8 && !ends.iter().all(|e| e.is_some_and(|e| c.contains(&e))) {
                        t["confidence_given"] = t["confidence"].clone();
                        t["confidence"] = json!(0.79);
                    }
                }
            }
            // Refuse once with the reasons so the map can be fixed; a second call is accepted, problems and all.
            let mut problems = shape_problems(&args);
            if let Some(capture) = &self.settings.capture {
                problems.extend(self.already_filed(capture, &args));
                problems.extend(self.odd_chapters(capture, &args));
                // Every episode must start on a chapter mark: the rip is split by chapter number.
                let checks = self.snap_to_chapters(capture, &mut args);
                for c in &checks {
                    problems.extend(c.get("problems").and_then(Value::as_array).into_iter().flatten().filter_map(|p| p.as_str().map(String::from)));
                }
                args["chapter_check"] = Value::Array(checks);
            }
            let tried = self.run_dir.join("episodes.refused.json");
            if !problems.is_empty() && !tried.exists() {
                fs::write(&tried, pretty(&args))?;
                anyhow::bail!("not recorded, fix and call `episodes` again: {}", problems.join("; "));
            }
        }
        fs::write(self.run_dir.join(fname), pretty(&args))?;
        let mut recorded = Value::Null;
        if self.settings.record {
            // The pipeline reads identify.json / episodes.json from the run folder; one write, never replaced.
            let dst = self.run_dir.join(if episodes { "episodes.json" } else { "identify.json" });
            let mut keep = args.clone();
            keep["written"] = json!(utc_z());
            keep["capture"] = json!(self.settings.capture);
            if !episodes {
                keep["identifier_revision"] = json!(crate::identify::IDENTIFIER_REVISION);
            }
            fs::write(dst, pretty(&keep))?;
            recorded = json!(true);
        }
        let said = if recorded.is_null() { "Noted." } else { "Recorded." };
        let msg = if !episodes && answer_kind == "series" {
            format!("{said} Now map the episodes (chapters, then read the episode cards or credits) and call `episodes` once, last.")
        } else {
            format!("{said} The run is over: stop here.")
        };
        let mut logged = args;
        logged["recorded"] = recorded;
        Ok((vec![text(msg)], logged))
    }

    /// Check each multi-episode title's starts against the title's chapter marks: the rip is split by chapter
    /// number, and the disc image's seconds drift from the ripped file's (Cowboy Bebop: 12 s by episode 9).
    /// Fills start_chapters where the identifier gave only seconds, and flags a start far from any mark or a
    /// chapter number the identifier gave that disagrees with its own seconds.
    fn snap_to_chapters(&self, capture: &str, args: &mut Value) -> Vec<Value> {
        let mut checks = Vec::new();
        let Some(ts) = args.get_mut("titles").and_then(Value::as_array_mut) else { return checks };
        for t in ts.iter_mut().filter(|t| t.is_object()) {
            let starts: Vec<f64> = t.get("starts_s").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| float(Some(x))).collect()).unwrap_or_default();
            if starts.len() < 2 {
                continue;
            }
            let title = t.get("title").cloned().unwrap_or(Value::Null);
            let marks = (self.backend.call)("chapters", &json!({"capture": capture, "title": title})).and_then(|r| {
                r.get("starts_s")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|x| x.as_f64()).collect::<Vec<f64>>())
                    .filter(|m| !m.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("no chapter marks"))
            });
            let marks = match marks {
                Ok(m) => m,
                Err(e) => {
                    checks.push(json!({"title": title, "error": format!("{e:#}")}));
                    continue;
                }
            };
            let snapped = snap(&starts, &marks);
            let chapters: Vec<i64> = snapped.iter().filter_map(|x| x["chapter"].as_i64()).collect();
            let off = |x: &Value| x["off_s"].as_f64().unwrap_or(0.0);
            let mut problems: Vec<String> = snapped
                .iter()
                .enumerate()
                .filter(|(_, x)| off(x) > SNAP_WARN_S)
                .map(|(i, x)| format!("episode {} starts {} s from the nearest chapter mark", i + 1, x["off_s"]))
                .collect();
            let given = ints(t.get("start_chapters"));
            if !given.is_empty() && given != chapters {
                problems.push(format!("start_chapters {given:?} disagree with the starts_s, which fall on chapters {chapters:?}"));
            }
            if given.is_empty() {
                t["start_chapters"] = json!(chapters);
            }
            if chapters.iter().collect::<HashSet<_>>().len() != chapters.len() {
                problems.push(format!("two episodes snap to the same chapter: {chapters:?}"));
            }
            let max_off = snapped.iter().map(off).fold(0.0, f64::max);
            checks.push(json!({"title": title, "chapters": chapters, "max_off_s": max_off, "problems": problems}));
        }
        checks
    }

    /// A title mapped as one episode with far more chapters than the disc's other one-episode titles is
    /// usually a music-video reel cut by song (JEM_S1_D1 title 3: 22 chapters of about 70 s, against 6 for
    /// each episode), however well one of its song captions matches an episode title.
    fn odd_chapters(&self, capture: &str, args: &Value) -> Vec<String> {
        let Ok(dt) = (self.backend.call)("disc_titles", &json!({"capture": capture})) else { return vec![] };
        let chap: std::collections::HashMap<i64, i64> = dt
            .get("titles")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|t| Some((int(t.get("dvd_title"))?, int(t.get("chapters")).unwrap_or(0))))
            .collect();
        let single: Vec<i64> = titles_of(args).iter().filter(|t| episode_numbers(t).len() == 1).filter_map(|t| int(t.get("title"))).collect();
        let mut counts: Vec<i64> = single.iter().map(|t| chap.get(t).copied().unwrap_or(0)).collect();
        counts.sort();
        if counts.len() < 3 {
            return vec![];
        }
        let median = counts[counts.len() / 2];
        if median == 0 {
            return vec![];
        }
        single
            .iter()
            .filter(|t| chap.get(t).copied().unwrap_or(0) >= 3 * median)
            .map(|t| {
                format!(
                    "title {t} is mapped as one episode but has {} chapters, against {median} for this disc's other \
                     one-episode titles: a title cut that finely is usually a music-video reel or a compilation. Look at \
                     it (several frames across its length) before you keep it",
                    chap[t]
                )
            })
            .collect()
    }

    /// Episodes the map gives that the library already held when this disc was imaged, numbered in the
    /// library's own order. A music reel before the first confirmed episode was counted as the episode just
    /// filed (JEM_S1_D3: title 3 as s02e08).
    fn already_filed(&self, capture: &str, args: &Value) -> Vec<String> {
        let Ok(ident) = fs::read_to_string(self.run_dir.join("review.identifier.json")).map_err(anyhow::Error::from).and_then(|s| Ok(serde_json::from_str::<Value>(&s)?)) else {
            return vec![];
        };
        let Ok(lib) = (self.backend.call)("library_order", &json!({"id": ident.get("tmdb_id"), "capture": capture})) else { return vec![] };
        if !truthy(lib.get("in_library")) {
            return vec![];
        }
        if let Some(group) = lib.pointer("/library_order/group").and_then(Value::as_str).filter(|g| !g.is_empty())
            && !args.get("order").and_then(Value::as_str).unwrap_or("").contains(group) {
            return vec![];
        }
        let mut have = HashSet::new();
        for (k, eps) in lib.get("library_episodes").and_then(Value::as_object).into_iter().flatten() {
            let Some(se) = k.split_whitespace().last().and_then(|s| s.parse::<i64>().ok()) else { continue };
            for e in ints(Some(eps)) {
                have.insert((se, e));
            }
        }
        let (mut per_title, mut total, mut dups) = (Vec::new(), 0, 0);
        for t in titles_of(args) {
            let se = int(t.get("season")).filter(|s| *s != 0).or(int(ident.get("season")).filter(|s| *s != 0)).unwrap_or(1);
            let nums = episode_numbers(&t);
            total += nums.len();
            let confirmed = ints(t.get("confirmed"));
            let dup: Vec<i64> = nums.iter().copied().filter(|n| have.contains(&(se, *n))).collect();
            dups += dup.len();
            let unconf: Vec<String> = dup.iter().filter(|n| !confirmed.contains(n)).map(|n| format!("s{se:02}e{n:02}")).collect();
            if !unconf.is_empty() {
                per_title.push((show(t.get("title")), unconf));
            }
        }
        // A disc that repeats every episode is another copy (a re-rip, another edition): fine. One that repeats
        // only some, unconfirmed, has probably counted something else (a music reel, a recap) as the episode before.
        if per_title.is_empty() || dups == total {
            return vec![];
        }
        per_title
            .into_iter()
            .map(|(t, d)| {
                format!(
                    "title {t}: {} already in the library before this disc was imaged, while the rest of this map is \
                     new. Check that the title is that episode (its card or credits); if it is something else (a music \
                     reel, a recap), leave it out",
                    d.join(", ")
                )
            })
            .collect()
    }

    fn render(&self, name: &str, result: Value) -> anyhow::Result<Outcome> {
        if name == "scan" {
            return self.render_scan(result);
        }
        if name == "menus" {
            return self.render_menus(result);
        }
        Ok((vec![text(pretty(&result))], result))
    }

    /// The menus JSON as text, each page's picture saved in the run folder and shown after it.
    fn render_menus(&self, result: Value) -> anyhow::Result<Outcome> {
        let mut logged = result;
        let mut pictures = Vec::new();
        for p in logged.get_mut("pages").and_then(Value::as_array_mut).into_iter().flatten() {
            let Some(b64) = p.as_object_mut().and_then(|o| o.remove("image_jpeg_b64")) else { continue };
            let Some(b64) = b64.as_str().filter(|s| !s.is_empty()).map(str::to_string) else { continue };
            let n = p.get("page").and_then(Value::as_u64).unwrap_or(0);
            let rel = format!("images/{}-{:03}-menu-{n:02}.jpg", self.role, self.seq);
            match base64::engine::general_purpose::STANDARD.decode(&b64) {
                Ok(bytes) => {
                    fs::write(self.run_dir.join(&rel), bytes)?;
                    p["image"] = json!(rel);
                }
                Err(e) => p["image_error"] = json!(format!("bad base64: {e}")),
            }
            pictures.push((n, b64));
        }
        // Compact JSON: a disc with many pages gives tens of KB.
        let mut parts = vec![text(serde_json::to_string(&logged)?)];
        for (n, b64) in pictures {
            parts.push(text(format!("Menu page {n}:")));
            parts.push(image(&b64));
        }
        Ok((parts, logged))
    }

    fn render_scan(&self, result: Value) -> anyhow::Result<Outcome> {
        let frames = result.get("frames").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut head = format!("Scan of {}", show(result.get("source")));
        if let Some(d) = result.get("duration_s").and_then(Value::as_f64).filter(|d| *d != 0.0) {
            head += &format!(" ({d:.0} s long)");
        }
        head += &format!(", {} frames at {} px", frames.len(), show(result.get("width")));
        if let Some(crop) = result.get("crop").filter(|c| truthy(Some(c))) {
            let c = crop.as_array().map(|a| a.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(", ")).unwrap_or_else(|| crop.to_string());
            head += &format!(", crop [{c}]");
        }
        head += ". Sheet reads left to right, top to bottom; each frame is stamped with its time.";
        let mut lines = vec![head];
        for fr in &frames {
            let t = show(fr.get("time_s"));
            if truthy(fr.get("error")) {
                lines.push(format!("{t} s: {}", show(fr.get("error"))));
            } else if let Some(txt) = fr.get("text") {
                let txt = txt.as_str().filter(|s| !s.is_empty()).unwrap_or("(no text)");
                lines.push(format!("{t} s OCR: {txt}"));
            }
        }
        if !frames.is_empty() && frames.iter().all(|fr| truthy(fr.get("error"))) {
            lines.push(STILL_TITLE_HINT.into());
        }
        let mut logged = result.clone();
        let sheet = logged.as_object_mut().and_then(|o| o.remove("sheet_jpeg_b64"));
        let mut parts = vec![text(lines.join("\n"))];
        if let Some(b64) = sheet.as_ref().and_then(Value::as_str).filter(|s| !s.is_empty()) {
            let rel = format!("images/{}-{:03}-scan.jpg", self.role, self.seq);
            match base64::engine::general_purpose::STANDARD.decode(b64) {
                Ok(bytes) => {
                    fs::write(self.run_dir.join(&rel), bytes)?;
                    logged["sheet"] = json!(rel);
                }
                Err(e) => logged["sheet_error"] = json!(format!("bad base64: {e}")),
            }
            parts.push(image(b64));
        }
        Ok((parts, logged))
    }
}

/// Problems with the shape of an episode map, before anything is looked up.
fn shape_problems(args: &Value) -> Vec<String> {
    static SONG: OnceLock<Regex> = OnceLock::new();
    let song = SONG.get_or_init(|| Regex::new(r"(?i)\bsong captions?\b|\blyric|\bmusic[- ]video").unwrap());
    let mut problems = Vec::new();
    for t in titles_of(args) {
        let title = show(t.get("title"));
        let nums = episode_numbers(&t);
        let given = ints(t.get("numbers"));
        if let (Some(first), Some(last)) = (given.first(), given.last())
            && (Some(*first), Some(*last)) != (int(t.get("first")), int(t.get("last"))) {
            problems.push(format!("title {title}: `numbers` must run from `first` to `last`"));
        }
        // A song caption that shares words with an episode title ("Only The Beginning") is not a title
        // card: JEM_S1_D1's music reel was confirmed as s01e01 on one, its `how` calling it a song caption.
        let how: Vec<&str> = t.get("how").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
        if let Some(s) = how.iter().find(|h| song.is_match(h))
            && truthy(t.get("confirmed")) {
            let short: String = s.chars().take(80).collect();
            problems.push(format!(
                "title {title}: confirmed on a song caption or lyric ({short:?}); a song is not an episode's title \
                 card. Confirm it from a title card or credits, or leave the title out if it is a music reel"
            ));
        }
        if nums.len() > 1 && !(truthy(t.get("start_chapters")) || truthy(t.get("starts_s"))) {
            problems.push(format!(
                "title {title} holds {} episodes but gives no `start_chapters`; if they are separate DVD titles, give one entry per title",
                nums.len()
            ));
        }
    }
    problems
}

fn append_line(path: &Path, v: &Value) -> std::io::Result<()> {
    let mut f = fs::OpenOptions::new().create(true).append(true).open(path)?;
    f.write_all(format!("{v}\n").as_bytes())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn fake_call(op: &str, args: &Value) -> anyhow::Result<Value> {
        match op {
            "disc_titles" => Ok(json!({"capture": args["capture"], "content_hash": "ABC", "titles": [
                {"dvd_title": 1, "length_s": 1300, "chapters": "6"},
                {"dvd_title": 2, "length_s": 1300, "chapters": "6"},
                {"dvd_title": 3, "length_s": 1500, "chapters": "22"},
                {"dvd_title": 4, "length_s": 1300, "chapters": 6}]})),
            "chapters" => Ok(json!({"starts_s": [0.0, 300.0, 600.0, 1300.0, 1600.0, 1900.0]})),
            "library_order" => Ok(json!({"in_library": false, "seen_capture": args.get("capture")})),
            "tmdb_search" => crate::util::refuse("TMDb is not configured"),
            "scan" => Ok(json!({"source": "title 1", "duration_s": 1300.4, "width": 240, "crop": [0, 0.6, 1, 0.4],
                "frames": [{"time_s": 1.5, "text": "HELLO"}, {"time_s": 3.0, "text": ""}],
                "sheet_jpeg_b64": base64::engine::general_purpose::STANDARD.encode(b"\xff\xd8jpeg")})),
            "menus" => Ok(json!({"menus": true, "capture": args["capture"], "pages": [
                {"page": 1, "buttons": [{"button": 1, "text": "EPISODES", "target": {"page": 2}}],
                 "image_jpeg_b64": base64::engine::general_purpose::STANDARD.encode(b"\xff\xd8one")},
                {"page": 2, "buttons": [{"button": 1, "text": "BOUNTY HUNTERS", "target": {"dvd_title": 3, "length_s": 1353}}],
                 "image_jpeg_b64": base64::engine::general_purpose::STANDARD.encode(b"\xff\xd8two")}]})),
            other => anyhow::bail!("no op {other}"),
        }
    }

    pub fn fake_discdb(hash: &str) -> Option<Value> {
        (hash == "ABC").then(|| json!({"title": "Fake"}))
    }

    pub fn runner(dir: &Path, role: &str, capture: Option<&str>, record: bool) -> Runner {
        let settings = Settings { capture: capture.map(String::from), record, discdb: true, drop: HashSet::new() };
        Runner::with(dir, role, settings, Backend { call: fake_call, discdb: fake_discdb }).unwrap()
    }

    fn log(dir: &Path, role: &str) -> Vec<Value> {
        fs::read_to_string(dir.join(format!("tool_calls.{role}.jsonl"))).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    #[test]
    fn roles_name_known_tools() {
        for (_, names) in ROLES {
            for n in *names {
                assert!(tool(n).is_some(), "{n}");
            }
        }
        let drop = ["scan".to_string()].into_iter().collect();
        assert!(!role_tools("identifier", &drop).contains(&"scan"));
        assert!(role_tools("nobody", &HashSet::new()).is_empty());
    }

    #[test]
    fn disc_titles_gets_thediscdb_and_is_logged() {
        let d = tempfile::tempdir().unwrap();
        let mut r = runner(d.path(), "identifier", Some("X-1-2"), true);
        let (parts, err) = r.call("disc_titles", &json!({"capture": "X-1-2"}));
        assert!(!err);
        let shown: Value = serde_json::from_str(parts[0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(shown["thediscdb"]["title"], "Fake");
        let l = log(d.path(), "identifier");
        assert_eq!(l[0]["seq"], 1);
        assert_eq!(l[0]["ok"], true);
        assert!(l[0]["time"].as_str().unwrap().ends_with('Z'));
    }

    #[test]
    fn refused_and_unavailable_tools_are_errors_the_agent_sees() {
        let d = tempfile::tempdir().unwrap();
        let mut r = runner(d.path(), "identifier", None, true);
        let (parts, err) = r.call("tmdb_search", &json!({"query": "x"}));
        assert!(err);
        assert_eq!(parts[0]["text"], "ERROR: TMDb is not configured");
        let (_, err) = r.call("approve", &json!({}));
        assert!(err);
        let l = log(d.path(), "identifier");
        assert_eq!(l[0]["error"], "Refused: TMDb is not configured");
        assert!(l[1]["error"].as_str().unwrap().contains("not available to identifier"));
        // A second runner continues the numbering.
        let mut r2 = runner(d.path(), "identifier", None, true);
        r2.call("tmdb_search", &json!({}));
        assert_eq!(log(d.path(), "identifier")[2]["seq"], 3);
    }

    #[test]
    fn library_order_gets_the_capture() {
        let d = tempfile::tempdir().unwrap();
        let mut r = runner(d.path(), "identifier", Some("CAP"), true);
        let (parts, _) = r.call("library_order", &json!({"id": 1}));
        assert!(parts[0]["text"].as_str().unwrap().contains("\"seen_capture\": \"CAP\""));
    }

    #[test]
    fn scan_saves_the_sheet_and_returns_an_image() {
        let d = tempfile::tempdir().unwrap();
        let mut r = runner(d.path(), "identifier", None, true);
        let (parts, err) = r.call("scan", &json!({"capture": "C", "title": 1}));
        assert!(!err);
        let t = parts[0]["text"].as_str().unwrap();
        assert!(t.starts_with("Scan of title 1 (1300 s long), 2 frames at 240 px, crop [0, 0.6, 1, 0.4]."), "{t}");
        assert!(t.contains("1.5 s OCR: HELLO") && t.contains("3.0 s OCR: (no text)"), "{t}");
        assert_eq!(parts[1]["type"], "image");
        assert_eq!(parts[1]["mimeType"], "image/jpeg");
        let l = log(d.path(), "identifier");
        assert_eq!(l[0]["result"]["sheet"], "images/identifier-001-scan.jpg");
        assert!(l[0]["result"].get("sheet_jpeg_b64").is_none());
        assert_eq!(fs::read(d.path().join("images/identifier-001-scan.jpg")).unwrap(), b"\xff\xd8jpeg");
    }

    #[test]
    fn menus_saves_each_page_and_returns_the_pictures() {
        let d = tempfile::tempdir().unwrap();
        // Not given to a role yet: the renderer on its own.
        let r = runner(d.path(), "identifier", None, true);
        fs::create_dir_all(d.path().join("images")).unwrap();
        let (parts, logged) = r.render("menus", fake_call("menus", &json!({"capture": "C"})).unwrap()).unwrap();
        let t = parts[0]["text"].as_str().unwrap();
        assert!(t.contains("BOUNTY HUNTERS") && !t.contains("image_jpeg_b64"), "{t}");
        assert_eq!(parts[1]["text"], "Menu page 1:");
        assert_eq!(parts[2]["type"], "image");
        assert_eq!(parts[4]["type"], "image");
        let rel = logged["pages"][1]["image"].as_str().unwrap();
        assert!(rel.starts_with("images/identifier-") && rel.ends_with("-menu-02.jpg"), "{rel}");
        assert!(logged["pages"][1].get("image_jpeg_b64").is_none());
        assert_eq!(fs::read(d.path().join(rel)).unwrap(), b"\xff\xd8two");
    }

    #[test]
    fn identify_needs_title_and_id_then_records_once() {
        let d = tempfile::tempdir().unwrap();
        let mut r = runner(d.path(), "identifier", Some("CAP"), true);
        let (p, err) = r.call("identify", &json!({"kind": "movie", "confidence": 0.9, "evidence": [], "notes": ""}));
        assert!(err && p[0]["text"].as_str().unwrap().contains("needs `title` and `tmdb_id`"));
        let (p, err) = r.call("identify", &json!({"kind": "movie", "title": "Up", "tmdb_id": 14160, "confidence": 0.9, "evidence": [], "notes": ""}));
        assert!(!err);
        assert_eq!(p[0]["text"], "Recorded. The run is over: stop here.");
        let rec: Value = serde_json::from_str(&fs::read_to_string(d.path().join("identify.json")).unwrap()).unwrap();
        assert_eq!(rec["capture"], "CAP");
        assert!(rec["written"].is_string());
        assert!(d.path().join("review.identifier.json").exists());
        let (_, err) = r.call("identify", &json!({"kind": "unknown", "confidence": 0, "evidence": [], "notes": ""}));
        assert!(err);
        assert_eq!(log(d.path(), "identifier")[1]["result"]["recorded"], true);
    }

    /// A disc TMDb does not list: a title and `unlisted`, no id. With an id as well, refused.
    #[test]
    fn identify_takes_an_unlisted_answer() {
        let d = tempfile::tempdir().unwrap();
        let mut r = runner(d.path(), "identifier", Some("PD_BRAHMS-20261220-1710"), true);
        let u = json!({"searched": ["tmdb_search 'Playdate with Brahms': no results"], "rejected": [], "kids": true, "kids_evidence": "Lisa & Linda sing to puppets"});
        let (p, err) = r.call("identify", &json!({"kind": "movie", "title": "Let's Have a Playdate with Brahms", "tmdb_id": 5, "unlisted": u, "confidence": 0.9, "evidence": [], "notes": ""}));
        assert!(err && p[0]["text"].as_str().unwrap().contains("not both"), "{p:?}");
        let (p, err) = r.call("identify", &json!({"kind": "movie", "unlisted": u, "confidence": 0.9, "evidence": [], "notes": ""}));
        assert!(err && p[0]["text"].as_str().unwrap().contains("unlisted answer needs `title`"), "{p:?}");
        let (_, err) = r.call("identify", &json!({"kind": "movie", "title": "Let's Have a Playdate with Brahms", "year": 2007, "unlisted": u, "confidence": 0.9, "evidence": [], "notes": ""}));
        assert!(!err);
        let rec: Value = serde_json::from_str(&fs::read_to_string(d.path().join("identify.json")).unwrap()).unwrap();
        assert_eq!(rec["unlisted"]["kids"], true);
        assert!(crate::file::unlisted_answer(&rec));
    }

    #[test]
    fn no_record_notes_only() {
        let d = tempfile::tempdir().unwrap();
        let mut r = runner(d.path(), "identifier", None, false);
        let (p, err) = r.call("identify", &json!({"kind": "series", "title": "S", "tmdb_id": 1, "confidence": 0.9, "evidence": [], "notes": ""}));
        assert!(!err);
        assert!(p[0]["text"].as_str().unwrap().starts_with("Noted. Now map the episodes"));
        assert!(!d.path().join("identify.json").exists());
        assert_eq!(log(d.path(), "identifier")[0]["result"]["recorded"], Value::Null);
    }

    #[test]
    fn episodes_checks_refuse_once_then_accept() {
        let d = tempfile::tempdir().unwrap();
        let mut r = runner(d.path(), "identifier", Some("CAP"), true);
        let ep = json!({"notes": "", "titles": [
            {"title": 1, "season": 1, "first": 1, "last": 1, "confirmed": [1], "how": ["card"], "confidence": 0.9},
            {"title": 2, "season": 1, "first": 2, "last": 2, "confirmed": [], "how": [], "confidence": 0.9},
            {"title": 3, "season": 1, "first": 3, "last": 3, "confirmed": [3], "how": ["song caption 'Only'"], "confidence": 0.5},
            {"title": 4, "season": 1, "first": 4, "last": 6, "starts_s": [0, 610, 1290], "confirmed": [4, 6], "how": ["a", "b"], "confidence": 0.9}
        ]});
        let (_, err) = r.call("episodes", &ep);
        assert!(err, "identify first");
        r.call("identify", &json!({"kind": "series", "title": "S", "tmdb_id": 1, "season": 1, "confidence": 0.9, "evidence": [], "notes": ""}));
        let (p, err) = r.call("episodes", &ep);
        let msg = p[0]["text"].as_str().unwrap();
        assert!(err, "{msg}");
        assert!(msg.contains("title 3: confirmed on a song caption"), "{msg}");
        assert!(msg.contains("title 3 is mapped as one episode but has 22 chapters, against 6"), "{msg}");
        let refused: Value = serde_json::from_str(&fs::read_to_string(d.path().join("episodes.refused.json")).unwrap()).unwrap();
        assert_eq!(refused["titles"][1]["confidence"], 0.79);
        assert_eq!(refused["titles"][1]["confidence_given"], 0.9);
        assert_eq!(refused["titles"][3]["start_chapters"], json!([1, 3, 4]));
        let (p, err) = r.call("episodes", &ep);
        assert!(!err, "{}", p[0]["text"]);
        let rec: Value = serde_json::from_str(&fs::read_to_string(d.path().join("episodes.json")).unwrap()).unwrap();
        assert_eq!(rec["chapter_check"][0]["chapters"], json!([1, 3, 4]));
        assert_eq!(rec["chapter_check"][0]["max_off_s"], 10.0);
    }

    #[test]
    fn shape_problems_catch_missing_starts_and_bad_numbers() {
        let p = shape_problems(&json!({"titles": [
            {"title": 5, "first": 1, "last": 3, "confirmed": [], "how": []},
            {"title": 6, "first": 1, "last": 3, "numbers": [1, 2], "starts_s": [0, 1], "confirmed": [], "how": []}
        ]}));
        assert_eq!(p.len(), 2, "{p:?}");
        assert!(p[0].contains("holds 3 episodes but gives no `start_chapters`"));
        assert!(p[1].contains("`numbers` must run from `first` to `last`"));
    }

    #[test]
    fn approve_once() {
        let d = tempfile::tempdir().unwrap();
        let mut r = runner(d.path(), "reviewer", None, true);
        let v = json!({"approve": true, "confirmed_episodes": [], "problems": [], "notes": ""});
        assert!(!r.call("approve", &v).1);
        assert!(r.call("approve", &v).1);
        assert!(d.path().join("review.reviewer.json").exists());
        // A new review (pipeline::review) sets the earlier verdict aside first, so its approve is recorded.
        let old = crate::identify::move_aside(d.path(), "stale-review", crate::identify::REVIEWER_FILES, "again").unwrap().unwrap();
        assert!(old.join("review.reviewer.json").exists() && old.join("tool_calls.reviewer.jsonl").exists());
        let mut r = runner(d.path(), "reviewer", None, true);
        let no = json!({"approve": false, "confirmed_episodes": [], "problems": ["x"], "notes": ""});
        assert!(!r.call("approve", &no).1);
        assert_eq!(fs::read_to_string(d.path().join("review.reviewer.json")).unwrap(), pretty(&no));
    }

    #[test]
    fn snap_picks_nearest_mark() {
        let s = snap(&[0.0, 301.26], &[0.0, 120.0, 300.0]);
        assert_eq!(s[1]["chapter"], 3);
        assert_eq!(s[1]["off_s"], 1.3);
    }
}
