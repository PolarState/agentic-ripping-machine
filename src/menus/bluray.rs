//! Blu-ray HDMV menus: the pages of a disc's interactive-graphics menus, drawn and read, and where each button
//! goes. (owner: ops worker)
//!
//! An HDMV disc's index.bdmv names movie objects (MovieObject.bdmv) for the first playback, the top menu and
//! each title. A movie object is a list of navigation commands that set registers and play playlists; a
//! playlist whose clip carries an interactive-graphics (IG) stream with an always-on composition is a menu.
//! Its pages are listed in the IG stream's interactive composition (`ig`), each with button overlap groups of
//! buttons that have pictures (run-length coded bitmaps with a palette) and commands. Pressing a button runs its
//! commands: SetButtonPage shows another page of the same menu, PlayPL plays a playlist, JumpTitle/CallObject
//! run a title's or a movie object's commands. The menu is followed from the first playback and the top menu,
//! pressing every button on every page in the register state the page was reached with, through movie objects
//! (dispatchers that branch on registers), until a button reaches another page or menu, a playlist that is not
//! a menu (what disc_titles lists), or something that cannot be followed.
//!
//! A page is drawn over the menu clip's video frame (ffmpeg) at the time the composition shows: every button's
//! normal-state picture, outlined and numbered; OCR reads the text.

use super::bdindex::{self, Object};
use super::ig;
use super::mobj::{self, Cmd, Regs, Step};
use super::mpls::{self, Playlist};
use anyhow::Context;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// Bytes of a big clip looked at for an IG stream (a menu repeats its display sets every second or so).
const HEAD_BYTES: u64 = 48 << 20;
/// A playlist this short (seconds) that is not a menu is a transition a button plays through (a logo, a
/// bumper), not where it goes.
const SHORT_PL_S: f64 = 3.0;
/// Commands run while following one button before giving up.
const STEP_BUDGET: usize = 2000;
/// Menu pages listed at most.
const MAX_PAGES: usize = 200;

/// A Blu-ray's navigation: index.bdmv, MovieObject.bdmv and the playlists; the clips are read from `stream`
/// (BDMV/STREAM of a MakeMKV backup folder, already decrypted). From a capture's disc.iso there is no `stream`:
/// its clips are AACS-encrypted, so the navigation can be followed but no IG menu read.
pub struct Bd {
    pub stream: Option<PathBuf>,
    pub index: bdindex::Index,
    pub objects: Vec<mobj::MovieObject>,
    pub playlists: BTreeMap<u32, Playlist>,
    menus: HashMap<String, Vec<ig::Menu>>,
}

/// The playlist number of a file name like "00800.mpls".
fn playlist_number(name: &str) -> Option<u32> {
    let (stem, ext) = name.rsplit_once('.')?;
    ext.eq_ignore_ascii_case("mpls").then(|| stem.parse().ok()).flatten()
}

impl Bd {
    fn new(index: &[u8], mobj: &[u8], playlists: Vec<(u32, Vec<u8>)>, stream: Option<PathBuf>) -> anyhow::Result<Bd> {
        let index = bdindex::parse(index)?;
        let objects = mobj::parse(mobj)?;
        let playlists = playlists.into_iter().filter_map(|(n, d)| mpls::parse(&d).ok().map(|p| (n, p))).collect();
        Ok(Bd { stream, index, objects, playlists, menus: HashMap::new() })
    }

    /// A folder holding BDMV/.
    pub fn open(root: &Path) -> anyhow::Result<Bd> {
        let b = root.join("BDMV");
        let mut pls = Vec::new();
        for e in std::fs::read_dir(b.join("PLAYLIST"))? {
            let p = e?.path();
            if let Some(n) = p.file_name().and_then(|s| s.to_str()).and_then(playlist_number) {
                pls.push((n, std::fs::read(&p)?));
            }
        }
        let index = std::fs::read(b.join("index.bdmv")).context("index.bdmv")?;
        let mobj = std::fs::read(b.join("MovieObject.bdmv")).context("MovieObject.bdmv")?;
        Bd::new(&index, &mobj, pls, Some(b.join("STREAM")))
    }

    /// A disc image (UDF): the navigation files only.
    pub fn open_iso(iso: &Path) -> anyhow::Result<Bd> {
        let img = crate::udf::Image::open(iso)?;
        let mut pls = Vec::new();
        for (path, size) in img.walk()? {
            if let Some(name) = path.strip_prefix("/BDMV/PLAYLIST/")
                && let Some(n) = playlist_number(name)
                && size > 0
            {
                pls.push((n, img.read(&path, 4 << 20)?));
            }
        }
        let index = img.read("/BDMV/index.bdmv", 1 << 20)?;
        let mobj = img.read("/BDMV/MovieObject.bdmv", 16 << 20)?;
        Bd::new(&index, &mobj, pls, None)
    }

    pub fn clip_path(&self, clip: &str) -> Option<PathBuf> {
        self.stream.as_ref().map(|s| s.join(format!("{clip}.m2ts")))
    }

    /// The IG menus of a clip (cached), from its start (HEAD_BYTES).
    pub fn clip_menus(&mut self, clip: &str) -> anyhow::Result<&Vec<ig::Menu>> {
        if !self.menus.contains_key(clip) {
            let p = self.clip_path(clip).context("the clips of a disc.iso are encrypted")?;
            let mut f = std::fs::File::open(&p).with_context(|| format!("{}", p.display()))?;
            let mut data = Vec::new();
            use std::io::Read;
            (&mut f).take(HEAD_BYTES).read_to_end(&mut data)?;
            let mut all = Vec::new();
            for pid in ig::ig_pids(&data) {
                all.extend(ig::menus(&data, pid)?);
            }
            self.menus.insert(clip.to_string(), all);
        }
        Ok(&self.menus[clip])
    }

    /// The always-on menu a playlist shows (its first play item with an IG stream), if any.
    pub fn playlist_menu(&mut self, pl: u32) -> Option<(String, usize)> {
        let p = self.playlists.get(&pl)?.clone();
        for it in &p.items {
            if it.ig.is_empty() {
                continue;
            }
            let clip = match it.ig[0].subpath {
                Some(sp) => p.subpaths.get(sp as usize).and_then(|s| s.clips.first().cloned()).unwrap_or(it.clip.clone()),
                None => it.clip.clone(),
            };
            let pid = it.ig[0].pid;
            if let Ok(ms) = self.clip_menus(&clip)
                && let Some(i) = ms.iter().position(|m| m.pid == pid && m.ics.ui_model == 0 && !m.ics.pages.is_empty())
            {
                return Some((clip, i));
            }
        }
        None
    }
}

pub fn dump(root: &Path) -> anyhow::Result<()> {
    let mut bd = Bd::open(root)?;
    println!("first play {:?}, top menu {:?}", bd.index.first_play, bd.index.top_menu);
    for (i, t) in bd.index.titles.iter().enumerate() {
        println!("title {}: {:?}", i + 1, t);
    }
    for (i, o) in bd.objects.iter().enumerate() {
        println!("object {i}{}{}{}:", if o.resume { " (resumable)" } else { "" }, if o.menu_call_mask { " (menu call masked)" } else { "" }, if o.title_search_mask { " (title search masked)" } else { "" });
        for (k, c) in o.cmds.iter().enumerate() {
            println!("  {k:>3}: {c}");
        }
    }
    let pls: Vec<u32> = bd.playlists.keys().copied().collect();
    for n in pls {
        let p = bd.playlists[&n].clone();
        let mut clips: Vec<String> = p.items.iter().map(|i| i.clip.clone()).collect();
        let ig: Vec<String> = p.items.iter().flat_map(|i| i.ig.iter().map(|s| format!("{:#x}{}", s.pid, s.subpath.map(|x| format!(" sub {x}")).unwrap_or_default()))).collect();
        let still: Vec<String> = p.items.iter().filter(|i| i.still_mode != 0).map(|i| if i.still_mode == 1 { format!("{} s", i.still_time) } else { "infinite".into() }).collect();
        let angles = p.items.iter().map(|i| i.angles).max().unwrap_or(1);
        clips.dedup();
        println!("playlist {n:05}: {:.1} s, clips {clips:?}, marks {}, still {still:?}, angles {angles}, ig {ig:?}, subpaths {:?}", p.seconds(), p.marks.len(), p.subpaths.iter().map(|s| (s.kind, s.clips.clone())).collect::<Vec<_>>());
        if p.has_ig() {
            for it in &p.items {
                if it.ig.is_empty() || bd.clip_path(&it.clip).and_then(|p| p.metadata().ok()).map_or(0, |m| m.len()) == 0 {
                    continue;
                }
                let ms = bd.clip_menus(&it.clip)?;
                for m in ms {
                    println!("  clip {} IG {:#x} composition {} state {} model {}/{} at {:.2} s: {} pages, {} objects, {} palettes", it.clip, m.pid, m.ics.number, m.ics.state, m.ics.stream_model, m.ics.ui_model, m.at_s, m.ics.pages.len(), m.objects.len(), m.palettes.len());
                    for pg in &m.ics.pages {
                        println!("    page {} (in {:.1} s, out {:.1} s, default button {}, palette {}): {} BOGs", pg.id, pg.in_effects.seconds(), pg.out_effects.seconds(), pg.default_selected, pg.palette, pg.bogs.len());
                        for (k, g) in pg.bogs.iter().enumerate() {
                            for b in &g.buttons {
                                let size = m.objects.get(&b.normal.start).map(|o| format!("{}x{}", o.w, o.h)).unwrap_or("-".into());
                                let cmds: Vec<String> = b.cmds.iter().map(|c| c.to_string()).collect();
                                println!("      bog {k} button {} at {},{} {size} normal {}-{}{}: {}", b.id, b.x, b.y, b.normal.start, b.normal.end, if b.auto { " auto" } else { "" }, cmds.join("; "));
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- following commands

/// Where running commands ends.
#[derive(Debug, Clone, PartialEq)]
pub enum Stop {
    /// A playlist whose clip shows an always-on IG menu: (playlist, clip, menu index in the clip, page id).
    Menu { playlist: u32, clip: String, menu: usize, page: u8, regs: Box<Regs> },
    /// A playlist with an IG stream whose clip cannot be read (encrypted in disc.iso).
    EncryptedMenu { playlist: u32 },
    /// Another page of the menu the button is on.
    Page(u8),
    /// A playlist that is not a menu (what disc_titles lists).
    Playlist { playlist: u32, item: Option<u32>, mark: Option<u32>, seconds: f64 },
    /// A BD-J title: a Java program takes over (its menus are drawn by Java, not read here).
    Bdj { title: u32, bdjo: String },
    Unresolved(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub stop: Stop,
    /// Objects, titles and playlists passed through.
    pub via: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The disc's own flow from first playback or the top menu: playlists are played through.
    Explore,
    /// A button: the first playlist longer than SHORT_PL_S that is not a menu is where it goes.
    Button,
}

impl Bd {
    fn object_cmds(&self, o: Option<u32>) -> Vec<Cmd> {
        o.and_then(|o| self.objects.get(o as usize)).map(|m| m.cmds.clone()).unwrap_or_default()
    }

    /// Run commands: a button's (`obj` None) or a movie object's, then movie objects as they jump, call and play.
    pub fn follow(&mut self, start: &[Cmd], obj: Option<u32>, r: &mut Regs, mode: Mode) -> Outcome {
        let mut via = Vec::new();
        let mut stack: Vec<(Option<u32>, usize)> = Vec::new();
        let mut cur: Option<u32> = obj;
        let mut cmds: Vec<Cmd> = if obj.is_some() { self.object_cmds(obj) } else { start.to_vec() };
        let mut pc = 0usize;
        let mut steps = 0usize;
        let mut played: HashMap<u32, usize> = HashMap::new();
        let unresolved = |why: String, via: Vec<String>| Outcome { stop: Stop::Unresolved(why), via };
        loop {
            steps += 1;
            if steps > STEP_BUDGET {
                return unresolved(format!("gave up after {STEP_BUDGET} commands"), via);
            }
            let Some(c) = cmds.get(pc).copied() else {
                if let Some((o, p)) = stack.pop() {
                    cur = o;
                    cmds = self.object_cmds(o);
                    pc = p;
                    continue;
                }
                let at = cur.map_or("the button's commands".to_string(), |o| format!("movie object {o}"));
                return unresolved(format!("{at} ends without playing anything"), via);
            };
            let step = mobj::exec(&c, r);
            pc += 1;
            let mut target: Option<(u32, bool)> = None;
            match step {
                Step::Next | Step::Ignored => {}
                Step::Skip => pc += 1,
                Step::Goto(n) => pc = n,
                Step::Break => {
                    let Some((o, p)) = stack.pop() else {
                        return unresolved(format!("{} stops (Break)", cur.map_or("the button".into(), |o| format!("movie object {o}"))), via);
                    };
                    cur = o;
                    cmds = self.object_cmds(o);
                    pc = p;
                }
                Step::JumpObject(o) => target = Some((o, false)),
                Step::CallObject(o) => target = Some((o, true)),
                Step::JumpTitle(t) | Step::CallTitle(t) => {
                    let o = match t {
                        0xffff => self.index.top_menu.clone(),
                        0 => self.index.first_play.clone(),
                        _ => self.index.titles.get(t as usize - 1).cloned().unwrap_or(Object::None),
                    };
                    via.push(format!("title {t}"));
                    match o {
                        Object::Hdmv { movie_object } => {
                            stack.clear();
                            target = Some((movie_object as u32, false));
                        }
                        Object::Bdj { bdjo } => return Outcome { stop: Stop::Bdj { title: t, bdjo }, via },
                        Object::None => return unresolved(format!("no title {t}"), via),
                    }
                }
                Step::Resume => return unresolved("resumes the playback it interrupted".into(), via),
                Step::ButtonPage { page, .. } => {
                    if cur.is_none() && let Some(p) = page {
                        return Outcome { stop: Stop::Page(p as u8), via };
                    }
                }
                Step::Play { playlist, item, mark } => {
                    let Some(pl) = self.playlists.get(&playlist) else {
                        return unresolved(format!("no playlist {playlist:05}"), via);
                    };
                    let seconds = pl.seconds();
                    if pl.has_ig() && self.stream.is_none() {
                        return Outcome { stop: Stop::EncryptedMenu { playlist }, via };
                    }
                    if let Some((clip, menu)) = self.playlist_menu(playlist) {
                        let page = self.menus[&clip][menu].ics.pages.first().map_or(0, |p| p.id);
                        return Outcome { stop: Stop::Menu { playlist, clip, menu, page, regs: Box::new(r.clone()) }, via };
                    }
                    let n = played.entry(playlist).or_default();
                    *n += 1;
                    if *n > 3 {
                        return unresolved(format!("loops on playlist {playlist:05}"), via);
                    }
                    if mode == Mode::Button && seconds >= SHORT_PL_S {
                        return Outcome { stop: Stop::Playlist { playlist, item, mark, seconds }, via };
                    }
                    via.push(format!("plays {playlist:05}.mpls ({seconds:.0} s)"));
                    if cur.is_none() {
                        return unresolved(format!("the button plays {playlist:05}.mpls ({seconds:.0} s) and nothing after it"), via);
                    }
                }
            }
            if let Some((o, call)) = target {
                if o as usize >= self.objects.len() {
                    return unresolved(format!("no movie object {o}"), via);
                }
                if call {
                    stack.push((cur, pc));
                }
                via.push(format!("object {o}"));
                cur = Some(o);
                cmds = self.object_cmds(cur);
                pc = 0;
            }
        }
    }
}

pub fn trace(root: &Path) -> anyhow::Result<()> {
    let mut bd = Bd::open(root)?;
    for (name, o) in [("first play", bd.index.first_play.clone()), ("top menu", bd.index.top_menu.clone())] {
        let mut r = Regs::default();
        let out = match o {
            Object::Hdmv { movie_object } => bd.follow(&[], Some(movie_object as u32), &mut r, Mode::Explore),
            other => Outcome { stop: Stop::Unresolved(format!("{other:?}")), via: vec![] },
        };
        println!("{name}: {:?} via {}", out.stop, out.via.join(" > "));
    }
    Ok(())
}

// ---------------------------------------------------------------- the menus op on a Blu-ray

/// A playlist as the agent's other tools name it: disc_titles' `dvd_title` is the playlist number.
fn playlist_json(bd: &Bd, playlist: u32, mark: Option<u32>) -> Value {
    let mut j = json!({"playlist": format!("{playlist:05}.mpls"), "dvd_title": playlist});
    if let Some(p) = bd.playlists.get(&playlist) {
        j["length_s"] = json!(p.seconds().round() as i64);
        let mut clips: Vec<String> = p.items.iter().map(|i| format!("{}.m2ts", i.clip)).collect();
        clips.dedup();
        j["clips"] = json!(clips);
    }
    if let Some(m) = mark {
        j["chapter"] = json!(m + 1);
    }
    j
}

fn outcome_json(bd: &Bd, o: &Outcome) -> Value {
    let mut j = match &o.stop {
        Stop::Menu { playlist, clip, page, .. } => json!({"menu": format!("{playlist:05}.mpls"), "clip": format!("{clip}.m2ts"), "menu_page": page}),
        Stop::EncryptedMenu { playlist } => json!({"menu": format!("{playlist:05}.mpls"), "unreadable": "its clip is AACS-encrypted in disc.iso"}),
        Stop::Page(p) => json!({"menu_page": p}),
        Stop::Playlist { playlist, mark, .. } => playlist_json(bd, *playlist, *mark),
        Stop::Bdj { title, bdjo } => json!({"bd_j_title": title, "bdjo": bdjo}),
        Stop::Unresolved(why) => json!({"unresolved": why}),
    };
    if !o.via.is_empty() {
        j["via"] = json!(o.via);
    }
    j
}

/// Where the disc's first playback and top menu lead: their HDMV movie objects run (many discs' are stubs that
/// set registers and jump to a BD-J title).
fn entry(bd: &mut Bd, o: &Object) -> Option<Outcome> {
    match o {
        Object::Hdmv { movie_object } => Some(bd.follow(&[], Some(*movie_object as u32), &mut Regs::default(), Mode::Explore)),
        _ => None,
    }
}

/// The kind of program that draws the menus: BD-J when the first playback or top menu is a BD-J object or its
/// HDMV object jumps to a BD-J title, HDMV when it reaches an IG menu.
fn menu_kind(idx: &bdindex::Index, first: Option<&Outcome>, top: Option<&Outcome>) -> &'static str {
    let k = idx.menu_kind();
    if k != "hdmv" {
        return k;
    }
    let lead = |o: Option<&Outcome>| match o.map(|o| &o.stop) {
        Some(Stop::Bdj { .. }) => Some("bd-j"),
        Some(Stop::Menu { .. } | Stop::EncryptedMenu { .. }) => Some("hdmv"),
        _ => None,
    };
    lead(top).or_else(|| lead(first)).unwrap_or("hdmv")
}

/// The pages of the HDMV menus reached from `starts`, and where each button goes (no pictures yet).
fn map_menus(bd: &mut Bd, starts: &[&Outcome]) -> Vec<Value> {
    type State = (u32, String, usize, u8, Vec<(u16, u32)>);
    let mut seen: Vec<State> = Vec::new();
    let mut queue: std::collections::VecDeque<(u32, String, usize, u8, Regs, String)> = Default::default();
    for s in starts {
        if let Stop::Menu { playlist, clip, menu, page, regs } = &s.stop {
            queue.push_back((*playlist, clip.clone(), *menu, *page, (**regs).clone(), "the disc's start".into()));
        }
    }
    let mut pages = Vec::new();
    while let Some((pl, clip, mi, page, regs, from)) = queue.pop_front() {
        let st = (pl, clip.clone(), mi, page, regs.key());
        if seen.contains(&st) || pages.len() >= MAX_PAGES {
            continue;
        }
        seen.push(st);
        let menu = bd.menus[&clip][mi].clone();
        let Some(pg) = menu.ics.pages.iter().find(|p| p.id == page) else { continue };
        let n = pages.len() + 1;
        let mut buttons = Vec::new();
        for b in pg.bogs.iter().flat_map(|g| g.buttons.iter()) {
            let mut r = regs.clone();
            r.psr[10] = b.id as u32;
            r.psr[11] = page as u32;
            let o = bd.follow(&b.cmds, None, &mut r, Mode::Button);
            match &o.stop {
                Stop::Page(p) => queue.push_back((pl, clip.clone(), mi, *p, r.clone(), format!("page {n} button {}", b.id))),
                Stop::Menu { playlist, clip: c, menu: m, page: p, regs } => {
                    queue.push_back((*playlist, c.clone(), *m, *p, (**regs).clone(), format!("page {n} button {}", b.id)))
                }
                _ => {}
            }
            let rect = menu.objects.get(&b.normal.start).map(|o| [b.x, b.y, b.x + o.w.saturating_sub(1), b.y + o.h.saturating_sub(1)]);
            let mut bj = json!({"button": b.id, "rect": rect, "commands": b.cmds.iter().map(|c| c.to_string()).collect::<Vec<_>>(),
                "target": outcome_json(bd, &o)});
            if b.auto {
                bj["auto_action"] = json!(true);
            }
            buttons.push(bj);
        }
        pages.push(json!({"page": n, "where": format!("{pl:05}.mpls ({clip}.m2ts) IG page {page}"), "reached_from": from, "buttons": buttons}));
    }
    pages
}

/// The `menus` answer for a Blu-ray.
pub fn answer(cap: &str, bd: &mut Bd) -> Value {
    let first = entry(bd, &bd.index.first_play.clone());
    let top = entry(bd, &bd.index.top_menu.clone());
    let kind = menu_kind(&bd.index, first.as_ref(), top.as_ref());
    let (hdmv, bdj) = bd.index.title_kinds();
    let pages = if kind == "hdmv" { map_menus(bd, &[first.as_ref(), top.as_ref()].into_iter().flatten().collect::<Vec<_>>()) } else { vec![] };
    let mut j = json!({
        "menus": !pages.is_empty(),
        "capture": cap,
        "kind": "bluray",
        "menu_kind": kind,
        "first_play": bd.index.first_play,
        "top_menu": bd.index.top_menu,
        "titles": {"hdmv": hdmv, "bd-j": bdj},
    });
    if let Some(o) = &first {
        j["first_play_leads_to"] = outcome_json(bd, o);
    }
    if let Some(o) = &top {
        j["top_menu_leads_to"] = outcome_json(bd, o);
    }
    let note = match kind {
        "bd-j" => "Blu-ray menus not read: a Java (BD-J) program draws them, which this tool does not run".to_string(),
        "hdmv" if pages.is_empty() => "Blu-ray menus not read: the HDMV program reaches no interactive-graphics menu this tool could read".to_string(),
        "hdmv" => {
            j["pages"] = json!(pages);
            "HDMV menu pages with where each button goes (`dvd_title` is the playlist number disc_titles uses); the pages are not drawn or read yet".to_string()
        }
        _ => "Blu-ray menus not read: index.bdmv names no first-playback or top-menu object".to_string(),
    };
    j["note"] = json!(if pages.is_empty() { format!("{note}. Name the extras from disc_titles, the titles' own frames and the case.") } else { note });
    j
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIX: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/menus/");

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("{FIX}{name}")).unwrap()
    }

    /// Mad Men season 2 disc 2 (MAD_MEN_SEASON2_DISC2-20261217-2241): index.bdmv names HDMV movie objects for
    /// the first playback and the top menu, but they only jump to BD-J titles.
    fn mad_men() -> Bd {
        let pls = vec![(504, fixture("mad_men_s2d2.00504.mpls")), (686, fixture("mad_men_s2d2.00686.mpls"))];
        Bd::new(&fixture("mad_men_s2d2.index.bdmv"), &fixture("mad_men_s2d2.MovieObject.bdmv"), pls, None).unwrap()
    }

    #[test]
    fn mad_men_playlists() {
        let d = mad_men();
        let ep = &d.playlists[&686];
        assert_eq!(ep.items.len(), 1);
        assert_eq!(ep.items[0].clip, "00290");
        assert_eq!(ep.marks.len(), 6);
        assert_eq!(ep.seconds().round(), 2896.0);
        assert!(!ep.has_ig());
        let still = &d.playlists[&504];
        assert_eq!(still.items.iter().map(|i| i.clip.as_str()).collect::<Vec<_>>(), ["00241", "00240", "00240"]);
        assert_eq!(still.items.iter().filter(|i| i.still_mode == 2).count(), 2);
    }

    #[test]
    fn mad_men_hdmv_stubs_lead_to_bd_j() {
        let mut d = mad_men();
        assert_eq!(d.objects.len(), 3);
        assert_eq!(d.objects[0].cmds.len(), 2117);
        assert_eq!(d.index.menu_kind(), "hdmv");
        let j = answer("MAD_MEN_SEASON2_DISC2-20261217-2241", &mut d);
        assert_eq!(j["menu_kind"], "bd-j");
        assert_eq!(j["menus"], false);
        assert_eq!(j["first_play_leads_to"]["bd_j_title"], 5);
        assert_eq!(j["first_play_leads_to"]["bdjo"], "00005");
        assert_eq!(j["top_menu_leads_to"]["bd_j_title"], 1);
        assert_eq!(j["top_menu_leads_to"]["bdjo"], "00000");
    }

    #[test]
    fn dune_part_two_is_bd_j() {
        // Dune's index.bdmv names BD-J objects for both entries; its MovieObject.bdmv does not matter here.
        let mut d = Bd::new(&fixture("dune_part_two.index.bdmv"), &fixture("mad_men_s2d2.MovieObject.bdmv"), vec![], None).unwrap();
        let j = answer("DUNE_PART_TWO-20261221-0246", &mut d);
        assert_eq!(j["menus"], false);
        assert_eq!(j["menu_kind"], "bd-j");
        assert_eq!(j["top_menu"], json!({"type": "bdj", "bdjo": "00000"}));
        assert_eq!(j["titles"], json!({"hdmv": 8, "bd-j": 3}));
        assert!(j.get("top_menu_leads_to").is_none());
    }

    // ---- a made-up HDMV disc: one IG menu clip with two pages

    fn cmd(b0: u8, b1: u8, b2: u8, b3: u8, dst: u32, src: u32) -> Vec<u8> {
        let mut v = vec![b0, b1, b2, b3];
        v.extend(dst.to_be_bytes());
        v.extend(src.to_be_bytes());
        v
    }
    fn page_cmd(p: u32) -> Vec<u8> {
        cmd(0x51, 0x40, 0, 3, 0, 0x8000_0000 | p)
    }
    fn play(pl: u32) -> Vec<u8> {
        cmd(0x22, 0x80, 0, 0, pl, 0)
    }
    fn jump_object(o: u32) -> Vec<u8> {
        cmd(0x21, 0x80, 0, 0, o, 0)
    }
    fn jump_title(t: u32) -> Vec<u8> {
        cmd(0x21, 0x81, 0, 0, t, 0)
    }
    fn set_gpr(g: u32, v: u32) -> Vec<u8> {
        cmd(0x50, 0x40, 0, 1, g, v)
    }

    fn u16b(v: u16) -> [u8; 2] {
        v.to_be_bytes()
    }

    fn button(id: u16, x: u16, y: u16, cmds: &[Vec<u8>]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(u16b(id));
        b.extend(u16b(id)); // numeric select value
        b.push(0);
        b.extend(u16b(x));
        b.extend(u16b(y));
        for _ in 0..4 {
            b.extend(u16b(id));
        }
        b.extend(u16b(1));
        b.extend(u16b(1));
        b.extend([0, 0xff]);
        b.extend(u16b(1));
        b.extend(u16b(1));
        b.extend([0, 0xff]);
        b.extend(u16b(0xffff));
        b.extend(u16b(0xffff));
        b.extend(u16b(cmds.len() as u16));
        for c in cmds {
            b.extend(c);
        }
        b
    }

    fn page(id: u8, buttons: &[Vec<u8>]) -> Vec<u8> {
        let mut p = vec![id, 0];
        p.extend([0; 8]);
        p.extend([0, 0, 0, 0]); // in and out effects: no windows, no effects
        p.push(0);
        p.extend(u16b(1));
        p.extend(u16b(0xffff));
        p.push(0);
        p.push(1); // one BOG a button
        let mut out = p;
        *out.last_mut().unwrap() = buttons.len() as u8;
        for b in buttons {
            out.extend(u16b(0xffff));
            out.push(1);
            out.extend(b);
        }
        out
    }

    fn segment(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut s = vec![kind];
        s.extend(u16b(body.len() as u16));
        s.extend(body);
        s
    }

    /// Segments in PES packets on PID 0x1400, in 192-byte m2ts packets.
    fn m2ts(segments: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for (k, seg) in segments.iter().enumerate() {
            let pts = 90000u64 * (k as u64 + 1);
            let mut pes = vec![0, 0, 1, 0xbd];
            pes.extend(u16b((seg.len() + 8) as u16));
            pes.extend([0x81, 0x80, 5]);
            pes.extend([0x21 | ((pts >> 29) & 0xe) as u8, (pts >> 22) as u8, (pts >> 14) as u8 | 1, (pts >> 7) as u8, (pts << 1) as u8 | 1]);
            pes.extend(seg);
            for (i, chunk) in pes.chunks(184).enumerate() {
                let mut p = vec![0, 0, 0, 0, 0x47, if i == 0 { 0x54 } else { 0x14 }, 0x00, 0x10];
                p.extend(chunk);
                p.resize(192, 0xff);
                out.extend(p);
            }
        }
        out
    }

    fn made_up_disc() -> Bd {
        // A display set as on a disc: ICS (page 0: three buttons, page 1: two), PDS (entry 1 white), ODS 1 (4x2, colour 1), END.
        let pds = segment(0x14, &[0, 0, 1, 235, 128, 128, 255]);
        let rle = [1, 1, 1, 1, 0, 0, 1, 1, 1, 1, 0, 0];
        let mut ods = vec![0, 1, 0, 0xc0, 0, 0, (rle.len() + 4) as u8, 0, 4, 0, 2];
        ods.extend(rle);
        let p0 = page(0, &[
            button(1, 100, 100, &[page_cmd(1)]),
            button(2, 100, 200, &[play(686)]),
            button(3, 100, 300, &[set_gpr(5, 2), jump_object(1)]),
        ]);
        let p1 = page(1, &[button(1, 100, 100, &[page_cmd(0)]), button(2, 100, 200, &[jump_title(1)])]);
        let mut comp = vec![0x00];
        comp.extend([0; 10]);
        comp.extend([0, 0, 0]);
        comp.push(2);
        comp.extend(p0);
        comp.extend(p1);
        let mut ics = vec![0x07, 0x80, 0x04, 0x38, 0x10, 0, 0, 0x80, 0xc0];
        ics.extend(&(comp.len() as u32).to_be_bytes()[1..]);
        ics.extend(comp);
        let clip = m2ts(&[segment(0x18, &ics), pds, segment(0x15, &ods), segment(0x80, &[])]);
        // index: top menu = object 0 (PlayPL 900, the menu), title 1 = BD-J 00001
        let mut idx = fixture("dune_part_two.index.bdmv");
        let p = u32::from_be_bytes([idx[8], idx[9], idx[10], idx[11]]) as usize + 4;
        for e in [p, p + 12] {
            idx[e..e + 12].fill(0);
            idx[e] = 0x40;
        }
        let mut d = Bd::new(&idx, &fixture("mad_men_s2d2.MovieObject.bdmv"), vec![(686, fixture("mad_men_s2d2.00686.mpls"))], Some(PathBuf::from("/nonexistent"))).unwrap();
        let parse = |c: &[Vec<u8>]| c.iter().map(|b| Cmd::parse(b)).collect::<Vec<_>>();
        d.objects = vec![
            mobj::MovieObject { cmds: parse(&[play(900)]), ..Default::default() },
            mobj::MovieObject { cmds: parse(&[cmd(0x48, 0x40, 2, 0, 5, 2), cmd(0x42, 0xc2, 0, 0, 686, 2), play(686)]), ..Default::default() },
        ];
        d.index.titles = vec![Object::Bdj { bdjo: "00001".into() }];
        let mut menu_pl = d.playlists[&686].clone();
        menu_pl.items[0].clip = "00001".into();
        menu_pl.items[0].ig = vec![mpls::IgStream { pid: 0x1400, subpath: None }];
        menu_pl.items[0].out_time = menu_pl.items[0].in_time + 45000 * 30;
        d.playlists.insert(900, menu_pl);
        d.menus.insert("00001".into(), ig::menus(&clip, 0x1400).unwrap());
        d
    }

    #[test]
    fn ig_stream_decodes() {
        let d = made_up_disc();
        let m = &d.menus["00001"];
        assert_eq!(m.len(), 1);
        let ics = &m[0].ics;
        assert_eq!((ics.width, ics.height, ics.state, ics.ui_model), (1920, 1080, 2, 0));
        assert_eq!(ics.pages.len(), 2);
        assert_eq!(ics.pages[0].bogs.len(), 3);
        assert_eq!(ics.pages[0].bogs[2].buttons[0].cmds.len(), 2);
        assert_eq!(ics.pages[0].bogs[2].buttons[0].cmds[1].to_string(), "JumpObject 1");
        let o = &m[0].objects[&1];
        assert_eq!((o.w, o.h), (4, 2));
        assert!(o.pixels.iter().all(|&p| p == 1));
        assert_eq!(m[0].palettes[&0][&1], [235, 128, 128, 255]);
        assert_eq!(ig::rgb709(235, 128, 128), [255, 255, 255]);
    }

    #[test]
    fn hdmv_menu_buttons_map_to_pages_and_playlists() {
        let mut d = made_up_disc();
        let j = answer("MADE_UP", &mut d);
        assert_eq!(j["menu_kind"], "hdmv");
        assert_eq!(j["menus"], true);
        assert_eq!(j["top_menu_leads_to"]["menu"], "00900.mpls");
        let pages = j["pages"].as_array().unwrap();
        assert_eq!(pages.len(), 2);
        let t = |p: usize, b: usize| pages[p]["buttons"][b]["target"].clone();
        assert_eq!(t(0, 0)["menu_page"], 1);
        assert_eq!(t(0, 1)["dvd_title"], 686);
        assert_eq!(t(0, 1)["length_s"], 2896);
        assert_eq!(t(0, 2)["dvd_title"], 686);
        assert_eq!(t(0, 2)["chapter"], 3);
        assert_eq!(t(0, 2)["via"], json!(["object 1"]));
        assert_eq!(t(1, 0)["menu_page"], 0);
        assert_eq!(t(1, 1)["bd_j_title"], 1);
        assert_eq!(pages[0]["buttons"][0]["rect"], json!([100, 100, 103, 101]));
        assert_eq!(pages[1]["reached_from"], "page 1 button 1");
    }
}
