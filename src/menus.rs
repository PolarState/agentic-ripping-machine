//! DVD menus: every menu page of a disc image as a picture, the text on it, and what each button does.
//! (owner: ops worker)
//!
//! A DVD menu page is a menu program chain (PGC) whose cell carries buttons in its NAV packs' highlight
//! information. Pages are found the way a player meets them: from the first-play PGC and the menu keys (title
//! menu, each title set's root menu), then by pressing every button of every page found, each in the register
//! state the page was reached with. A button's command is run on a small DVD virtual machine (`vm`) through
//! any dispatcher PGCs, title-set changes and very short "dummy" titles until it lands on another page, a title
//! (the `dvd_title` numbers disc_titles reports, with the chapter when it is not the first) or something that
//! cannot be followed (resume, a loop), which is reported with the commands. Menu PGCs with buttons that no
//! path reached are listed afterwards.
//!
//! Each page is drawn from the menu VOB: the video frame at the moment its buttons become active (ffmpeg decodes
//! the VOBU), the subpicture (the highlight layer) over it with every button shown in its "selected" colours,
//! each button outlined and numbered. The text is read by OCR from the picture without the outlines and
//! highlights, and each line is given to the button whose rectangle it falls in (or the row it is on).
//!
//!   disc-ripper menus show CAPTURE OUTDIR     every page as OUTDIR/page-NN.jpg and the JSON as OUTDIR/menus.json
//!   disc-ripper menus map ISO|FIXTURE       the pages and where each button goes, as text
//!   disc-ripper menus dump ISO|FIXTURE [DOMAIN]   the title table and every PGC's commands (DOMAIN: "VTSM 2")
//!   disc-ripper menus fixture ISO OUT.fixture  the IFOs and the NAV packs the page search reads (test fixtures)
//!   disc-ripper menus serve ISO               the libdvdread reader (internal; see `dvdread`)
//!   disc-ripper menus bluray-dump DIR         a Blu-ray backup folder's titles, movie objects, playlists, IG pages
//!   disc-ripper menus bluray-trace DIR        where its first playback and top menu lead

pub mod bdindex;
pub mod bluray;
pub mod dvdread;
pub mod ifo;
pub mod ig;
pub mod mobj;
pub mod mpls;
pub mod nav;
pub mod vm;

use crate::ops;
use crate::util::refuse;
use anyhow::{Context, anyhow};
use base64::Engine as _;
use dvdread::{Disc, SECTOR};
use ifo::{Ifo, Pgc};
use nav::Highlight;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::Path;
use std::time::Duration;
use vm::{Link, Regs};

/// A title this short (seconds) is a dispatcher a button jumps through, not something it plays.
const DUMMY_TITLE_S: f64 = 3.0;
/// Menu video without buttons this long (seconds) is something a button plays, not a transition.
const MENU_VIDEO_S: f64 = 10.0;
/// Program chains entered while following one button before giving up.
const FOLLOW_BUDGET: usize = 200;
/// Pages followed at most (still galleries can have hundreds).
const MAX_PAGES: usize = 400;
/// Pages drawn when the call does not name them.
const MAX_DRAWN: usize = 30;
/// A PGC with this many pages whose buttons lead only to other pages is a gallery: its pages after the first
/// are listed in short.
const GALLERY_PAGES: usize = 3;
/// ... and a gallery page has at most this many buttons (previous, next, back, main menu, play).
const GALLERY_BUTTONS: usize = 5;
/// VOBUs looked at in a cell for its buttons (about a minute of video).
const MAX_VOBUS: usize = 120;
/// Sectors read around a page's frame for its subpicture (16 MB).
const SPU_WINDOW: u32 = 8192;
/// Sectors of video handed to ffmpeg for the frame (2 MB).
const FRAME_WINDOW: u32 = 1024;
/// Width of a page picture as the agent sees it.
pub const DEFAULT_WIDTH: u32 = 640;

/// A domain of the DVD virtual machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Dom {
    FirstPlay,
    Vmgm,
    Vtsm(u32),
    Title(u32),
}

impl Dom {
    /// The VOB file the domain's cells are in: 0 = VIDEO_TS.VOB, n = VTS_nn_0.VOB (menus only).
    fn vob(self) -> Option<u32> {
        match self {
            Dom::FirstPlay | Dom::Vmgm => Some(0),
            Dom::Vtsm(v) => Some(v),
            Dom::Title(_) => None,
        }
    }

    fn vts(self) -> Option<u32> {
        match self {
            Dom::Vtsm(v) | Dom::Title(v) => Some(v),
            _ => None,
        }
    }
}

impl fmt::Display for Dom {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Dom::FirstPlay => write!(f, "first play"),
            Dom::Vmgm => write!(f, "VMGM"),
            Dom::Vtsm(v) => write!(f, "VTSM {v}"),
            Dom::Title(v) => write!(f, "VTS {v}"),
        }
    }
}

/// A page: a cell of a menu PGC that has buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Key {
    pub dom: Dom,
    pub pgcn: u16,
    pub cell: u8,
}

/// Where following a button (or the disc's start) ends.
#[derive(Debug, Clone, PartialEq)]
pub enum Stop {
    Page(Key, Regs),
    /// A title: its chapter, the PGC that plays (MakeMKV lists each PGC of a title as an entry of its own),
    /// that PGC's length, and the angle (SPRM 3) chosen.
    Title { ttn: u32, chapter: u32, pgcn: u16, seconds: f64, angle: u16 },
    /// Video in a menu domain without buttons, long enough to be something to watch (an extra the disc keeps
    /// with its menus: MakeMKV rips titles only, so it is not among them).
    MenuVideo { dom: Dom, pgcn: u16, seconds: f64 },
    Exit,
    Unresolved(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub stop: Stop,
    /// The program chains and commands passed through, for the record.
    pub via: Vec<String>,
}

/// What a cell's NAV packs say about buttons.
#[derive(Debug, Clone)]
pub struct CellNav {
    pub highlight: Highlight,
    /// The VOBU (sector in the menu VOB) whose start shows the page, and its start time.
    pub vobu_sector: u32,
    pub vobu_s_ptm: u32,
    /// When the buttons become active (90 kHz).
    pub at_ptm: u32,
}

/// A disc's navigation: the IFOs and the menu language unit used.
pub struct Nav {
    pub vmg: Ifo,
    pub vts: BTreeMap<u32, Ifo>,
    /// The language unit used per menu VOB (0 = VMGM).
    pub lu: HashMap<u32, usize>,
    cells: HashMap<(u32, u32, u32), Option<CellNav>>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    /// Following the disc's own flow: titles are played through to their post commands.
    Explore,
    /// Following a button: the first real title is where it goes.
    Button,
}

enum At {
    Link(Link),
    Enter(Dom, u16, u8),
    Post(Dom, u16),
}

fn pick_lu(ifo: &Ifo) -> usize {
    ifo.menus.iter().position(|l| l.lang == "en").unwrap_or(0)
}

impl Nav {
    pub fn load(d: &mut dyn Disc) -> anyhow::Result<Nav> {
        let vmg_b = d.ifo(0)?.ok_or_else(|| anyhow!("no VIDEO_TS.IFO"))?;
        let vmg = ifo::parse(&vmg_b, 0)?;
        let mut vts = BTreeMap::new();
        let mut lu = HashMap::new();
        lu.insert(0, pick_lu(&vmg));
        for n in 1..=vmg.title_sets.min(99) {
            match d.ifo(n) {
                Ok(Some(b)) => match ifo::parse(&b, n) {
                    Ok(i) => {
                        lu.insert(n, pick_lu(&i));
                        vts.insert(n, i);
                    }
                    Err(e) => eprintln!("menus: VTS {n}: {e:#}"),
                },
                Ok(None) => {}
                Err(e) => eprintln!("menus: VTS {n}: {e:#}"),
            }
        }
        Ok(Nav { vmg, vts, lu, cells: HashMap::new() })
    }

    fn ifo_of(&self, vob: u32) -> Option<&Ifo> {
        if vob == 0 { Some(&self.vmg) } else { self.vts.get(&vob) }
    }

    /// The menu language unit used for a menu VOB.
    pub fn menus(&self, vob: u32) -> Option<&ifo::LangUnit> {
        self.ifo_of(vob)?.menus.get(*self.lu.get(&vob)?)
    }

    pub fn pgc(&self, dom: Dom, pgcn: u16) -> Option<&Pgc> {
        match dom {
            Dom::FirstPlay => self.vmg.first_play.as_ref(),
            Dom::Vmgm | Dom::Vtsm(_) => self.menus(dom.vob()?)?.pgcs.get((pgcn as usize).checked_sub(1)?).map(|m| &m.pgc),
            Dom::Title(v) => self.vts.get(&v)?.title_pgcs.get((pgcn as usize).checked_sub(1)?),
        }
    }

    /// The entry PGC of menu kind `kind` in a menu domain.
    fn entry(&self, dom: Dom, kind: u8) -> Option<u16> {
        self.menus(dom.vob()?)?.pgcs.iter().find(|m| m.entry && m.kind == kind).map(|m| m.pgcn)
    }

    /// The buttons of a menu cell, from the first NAV pack that has them.
    pub fn cell_nav(&mut self, d: &mut dyn Disc, dom: Dom, pgcn: u16, cell: u8) -> Option<CellNav> {
        let vob = dom.vob()?;
        let c = self.pgc(dom, pgcn)?.cells.get((cell as usize).checked_sub(1)?)?.clone();
        let key = (vob, c.first_sector, c.last_sector);
        if let Some(r) = self.cells.get(&key) {
            return r.clone();
        }
        let r = scan_cell(d, vob, c.first_sector, c.last_sector);
        self.cells.insert(key, r.clone());
        r
    }

    fn has_buttons(&mut self, d: &mut dyn Disc, dom: Dom, pgcn: u16, cell: u8) -> bool {
        self.cell_nav(d, dom, pgcn, cell).is_some()
    }

    fn title(&self, ttn: u32) -> Option<&ifo::Title> {
        self.vmg.titles.get((ttn as usize).checked_sub(1)?)
    }

    fn global_ttn(&self, vts: u32, vts_ttn: u32) -> Option<u32> {
        self.vmg.titles.iter().find(|t| t.vts == vts && t.vts_ttn == vts_ttn).map(|t| t.ttn)
    }

    /// The chapter (PTT) of a title that starts at program `pgn` of PGC `pgcn`.
    fn chapter(&self, vts: u32, vts_ttn: u32, pgcn: u16, pgn: u16) -> Option<u32> {
        let ptts = self.vts.get(&vts)?.ptts.get((vts_ttn as usize).checked_sub(1)?)?;
        ptts.iter().position(|&(c, p)| c == pgcn && p == pgn).map(|i| i as u32 + 1)
    }

    /// The program a cell is in.
    fn program_of(pgc: &Pgc, cell: u8) -> u16 {
        pgc.programs.iter().rposition(|&first| first <= cell).map_or(1, |i| i as u16 + 1)
    }

    /// Enter title `ttn` at chapter `ptt`: (dom, pgcn, first cell), registers set.
    fn enter_title(&self, ttn: u32, ptt: u32, r: &mut Regs) -> Result<(Dom, u16, u8), String> {
        let t = self.title(ttn).ok_or(format!("JumpTT to title {ttn}, which the disc does not have"))?;
        let ptts = self.vts.get(&t.vts).and_then(|v| v.ptts.get((t.vts_ttn as usize).checked_sub(1)?)).ok_or(format!("title {ttn}: no chapter table"))?;
        let &(pgcn, pgn) = ptts.get((ptt as usize).saturating_sub(1)).ok_or(format!("title {ttn} has no chapter {ptt}"))?;
        let pgc = self.pgc(Dom::Title(t.vts), pgcn).ok_or(format!("title {ttn}: no PGC {pgcn}"))?;
        let cell = pgc.programs.get((pgn as usize).saturating_sub(1)).copied().unwrap_or(1);
        r.sprm[4] = ttn as u16;
        r.sprm[5] = t.vts_ttn as u16;
        r.sprm[6] = pgcn;
        r.sprm[7] = ptt as u16;
        Ok((Dom::Title(t.vts), pgcn, cell))
    }

    /// Follow `start` from `from` (where the command runs) with registers `r` until a page, a title or a dead end.
    fn follow(&mut self, d: &mut dyn Disc, from: Key, start: At, r: &mut Regs, mode: Mode) -> Outcome {
        let mut via = Vec::new();
        let (mut dom, mut pgcn, mut cell) = (from.dom, from.pgcn, from.cell);
        let mut at = start;
        let mut seen: HashSet<(Dom, u16, Regs)> = HashSet::new();
        let mut run_pre = true;
        let unresolved = |via: Vec<String>, why: String| Outcome { stop: Stop::Unresolved(why), via };
        for _ in 0..FOLLOW_BUDGET {
            match at {
                At::Link(l) => {
                    let res = self.link(dom, pgcn, cell, l, r);
                    match res {
                        Ok(Some((a, pre))) => {
                            run_pre = pre;
                            at = a;
                        }
                        Ok(None) => return Outcome { stop: Stop::Exit, via },
                        Err(why) => return unresolved(via, why),
                    }
                }
                At::Enter(nd, np, nc) => {
                    (dom, pgcn, cell) = (nd, np, nc);
                    let Some(pgc) = self.pgc(dom, pgcn).cloned() else {
                        return unresolved(via, format!("{dom} PGC {pgcn} does not exist"));
                    };
                    if run_pre {
                        if !seen.insert((dom, pgcn, r.clone())) {
                            return unresolved(via, format!("loops back to {dom} PGC {pgcn}"));
                        }
                        if let Dom::Title(_) = dom {
                            r.sprm[6] = pgcn;
                        }
                        if let Some(l) = vm::run(&pgc.pre, r) {
                            via.push(format!("{dom} PGC {pgcn} pre: {l}"));
                            at = At::Link(l);
                            continue;
                        }
                    }
                    run_pre = true;
                    if pgc.cells.is_empty() {
                        at = At::Post(dom, pgcn);
                        continue;
                    }
                    if let Dom::Title(v) = dom {
                        let vts_ttn = r.sprm[5] as u32;
                        let ttn = self.global_ttn(v, vts_ttn).unwrap_or(r.sprm[4] as u32);
                        let pgn = Self::program_of(&pgc, cell);
                        let chapter = self.chapter(v, vts_ttn, pgcn, pgn).unwrap_or(1);
                        if mode == Mode::Button && pgc.seconds >= DUMMY_TITLE_S {
                            return Outcome { stop: Stop::Title { ttn, chapter, pgcn, seconds: pgc.seconds, angle: r.sprm[3] }, via };
                        }
                        via.push(format!("plays title {ttn} ({:.0} s)", pgc.seconds));
                    } else {
                        let first = (cell.max(1) as usize).min(pgc.cells.len());
                        for c in first..=pgc.cells.len() {
                            if self.has_buttons(d, dom, pgcn, c as u8) {
                                return Outcome { stop: Stop::Page(Key { dom, pgcn, cell: c as u8 }, r.clone()), via };
                            }
                        }
                        if mode == Mode::Button && pgc.seconds >= MENU_VIDEO_S {
                            return Outcome { stop: Stop::MenuVideo { dom, pgcn, seconds: pgc.seconds }, via };
                        }
                        via.push(format!("plays {dom} PGC {pgcn} (no buttons, {:.0} s)", pgc.seconds));
                    }
                    // Played through: cell commands, then the post commands.
                    let mut linked = None;
                    for c in pgc.cells.iter().skip((cell.max(1) - 1) as usize) {
                        if c.cmd > 0
                            && let Some(cmd) = pgc.cell_cmds.get(c.cmd as usize - 1)
                            && let Some(l) = vm::run(&[*cmd], r)
                        {
                            linked = Some(l);
                            break;
                        }
                    }
                    at = match linked {
                        Some(l) => {
                            via.push(format!("{dom} PGC {pgcn} cell command: {l}"));
                            At::Link(l)
                        }
                        None => At::Post(dom, pgcn),
                    };
                }
                At::Post(pd, pp) => {
                    let Some(pgc) = self.pgc(pd, pp).cloned() else {
                        return unresolved(via, format!("{pd} PGC {pp} does not exist"));
                    };
                    if let Some(l) = vm::run(&pgc.post, r) {
                        via.push(format!("{pd} PGC {pp} post: {l}"));
                        at = At::Link(l);
                    } else if pgc.next != 0 {
                        at = At::Enter(pd, pgc.next, 1);
                    } else {
                        return unresolved(via, format!("{pd} PGC {pp} ends without a link (playback stops)"));
                    }
                }
            }
        }
        unresolved(via, format!("still following after {FOLLOW_BUDGET} program chains"))
    }

    /// The PGCs a title plays (in chapter order, each once) with their lengths.
    pub fn title_pgcs(&self, ttn: u32) -> Vec<(u16, f64)> {
        let Some(t) = self.title(ttn) else { return vec![] };
        let Some(v) = self.vts.get(&t.vts) else { return vec![] };
        let Some(ptts) = v.ptts.get((t.vts_ttn as usize).saturating_sub(1)) else { return vec![] };
        let mut out: Vec<(u16, f64)> = Vec::new();
        for &(p, _) in ptts {
            if !out.iter().any(|o| o.0 == p) {
                out.push((p, v.title_pgcs.get((p as usize).saturating_sub(1)).map_or(0.0, |g| g.seconds)));
            }
        }
        out
    }

    /// Where a link goes from (dom, pgcn, cell): the next step and whether pre commands run, None for Exit.
    fn link(&self, dom: Dom, pgcn: u16, cell: u8, l: Link, r: &mut Regs) -> Result<Option<(At, bool)>, String> {
        let cur = self.pgc(dom, pgcn);
        let cell_count = cur.map_or(0, |p| p.cells.len()) as u8;
        let enter = |d: Dom, p: u16| Ok(Some((At::Enter(d, p, 1), true)));
        let in_pgc = |c: u8| Ok(Some((At::Enter(dom, pgcn, c), false)));
        let vts_here = dom.vts();
        Ok(match l {
            Link::Sub(op, _) => match op {
                1 => return in_pgc(cell.max(1)),
                2 if cell < cell_count => return in_pgc(cell + 1),
                3 if cell > 1 => return in_pgc(cell - 1),
                5..=7 => {
                    let p = cur.ok_or("no current PGC")?;
                    let pg = Self::program_of(p, cell.max(1)) as i32 + match op { 6 => 1, 7 => -1, _ => 0 };
                    let c = *p.programs.get((pg - 1).max(0) as usize).ok_or(format!("{l}: no such program"))?;
                    return in_pgc(c);
                }
                9 => return enter(dom, pgcn),
                10..=12 => {
                    let p = cur.ok_or("no current PGC")?;
                    let n = match op { 10 => p.next, 11 => p.prev, _ => p.goup };
                    if n == 0 {
                        return Err(format!("{l} from {dom} PGC {pgcn}, which has none"));
                    }
                    return enter(dom, n);
                }
                13 => Some((At::Post(dom, pgcn), false)),
                16 => return Err("RSM: resumes the title that was playing before the menu".into()),
                _ => return Err(format!("{l} from {dom} PGC {pgcn} cell {cell}")),
            },
            Link::PgcN(n) => return enter(dom, n),
            Link::CellN(c, _) => return in_pgc(c),
            Link::PgN(n, _) => {
                let p = cur.ok_or("no current PGC")?;
                let c = *p.programs.get((n as usize).saturating_sub(1)).ok_or(format!("{l}: no such program"))?;
                return in_pgc(c);
            }
            Link::PttN(n, _) => {
                let Dom::Title(_) = dom else { return Err(format!("{l} outside a title")) };
                let ttn = r.sprm[4] as u32;
                let (d, p, c) = self.enter_title(ttn, n as u32, r)?;
                Some((At::Enter(d, p, c), true))
            }
            Link::Exit => None,
            Link::JumpTT(n) => {
                let (d, p, c) = self.enter_title(n as u32, 1, r)?;
                Some((At::Enter(d, p, c), true))
            }
            Link::JumpVtsTT(n) | Link::JumpVtsPtt(n, _) => {
                let v = vts_here.ok_or(format!("{l} outside a title set"))?;
                let ttn = self.global_ttn(v, n as u32).ok_or(format!("{l}: title set {v} has no title {n}"))?;
                let ptt = if let Link::JumpVtsPtt(_, p) = l { p as u32 } else { 1 };
                let (d, p, c) = self.enter_title(ttn, ptt, r)?;
                Some((At::Enter(d, p, c), true))
            }
            Link::JumpFP | Link::CallFP => Some((At::Enter(Dom::FirstPlay, 0, 1), true)),
            Link::JumpVmgmMenu(m) | Link::CallVmgmMenu(m) => {
                let p = self.entry(Dom::Vmgm, m).ok_or(format!("{l}: the disc has no such menu"))?;
                return enter(Dom::Vmgm, p);
            }
            Link::JumpVmgmPgc(n) | Link::CallVmgmPgc(n) => return enter(Dom::Vmgm, n),
            Link::JumpVtsm(v, t, m) => {
                let v = if v == 0 { vts_here.ok_or(format!("{l} with no title set"))? } else { v as u32 };
                if t != 0 {
                    r.sprm[5] = t as u16;
                    if let Some(g) = self.global_ttn(v, t as u32) {
                        r.sprm[4] = g as u16;
                    }
                }
                let p = self.entry(Dom::Vtsm(v), m).ok_or(format!("{l}: title set {v} has no such menu"))?;
                return enter(Dom::Vtsm(v), p);
            }
            Link::CallVtsm(m) => {
                let v = vts_here.ok_or(format!("{l} outside a title set"))?;
                let p = self.entry(Dom::Vtsm(v), m).ok_or(format!("{l}: title set {v} has no such menu"))?;
                return enter(Dom::Vtsm(v), p);
            }
        })
    }
}

/// Hop through a cell's VOBUs (by the DSI's end address) for the first NAV pack with buttons; then on to the
/// VOBU in which they become active.
fn scan_cell(d: &mut dyn Disc, vob: u32, first: u32, last: u32) -> Option<CellNav> {
    let mut s = first;
    let mut found: Option<CellNav> = None;
    for _ in 0..MAX_VOBUS {
        if s > last {
            break;
        }
        let sec = d.menu(vob, s, 1).ok()?;
        if sec.len() < SECTOR {
            break;
        }
        let Some(pci) = nav::pci(&sec) else {
            s += 1; // not at a NAV pack: look at the next sector
            continue;
        };
        if let Some(f) = &mut found {
            if pci.vobu_e_ptm > f.at_ptm {
                f.vobu_sector = s;
                f.vobu_s_ptm = pci.vobu_s_ptm;
                return found;
            }
        } else if let Some(h) = pci.highlight.filter(|h| !h.buttons.is_empty()) {
            let at = h.start_ptm.max(pci.vobu_s_ptm);
            let done = at < pci.vobu_e_ptm || h.start_ptm == 0;
            let at = if h.start_ptm == 0 { pci.vobu_s_ptm } else { at };
            found = Some(CellNav { highlight: h, vobu_sector: s, vobu_s_ptm: pci.vobu_s_ptm, at_ptm: at });
            if done {
                return found;
            }
        }
        match nav::vobu_end(&sec) {
            Some(ea) if ea > 0 => s += ea + 1,
            _ => s += 1,
        }
    }
    found
}

/// A menu page found, with how it was reached and its buttons' targets.
pub struct Page {
    pub key: Key,
    pub regs: Regs,
    /// How it was first reached: from (page index, button), or a description.
    pub from: Option<(usize, u8)>,
    pub reached: String,
    /// Each button, its command, where it goes and what plays after that (when it is played through).
    pub buttons: Vec<(nav::Button, Option<vm::Cmd>, Outcome, Option<Outcome>)>,
}

/// Every page of a disc and where every button goes.
pub struct Map {
    pub pages: Vec<Page>,
    pub index: HashMap<Key, usize>,
    pub notes: Vec<String>,
}

/// Find the pages and follow every button.
pub fn map(d: &mut dyn Disc, n: &mut Nav) -> Map {
    let mut m = Map { pages: Vec::new(), index: HashMap::new(), notes: Vec::new() };
    let mut queue: VecDeque<usize> = VecDeque::new();
    let add = |m: &mut Map, q: &mut VecDeque<usize>, key: Key, regs: Regs, from: Option<(usize, u8)>, reached: String| -> Option<usize> {
        if let Some(&i) = m.index.get(&key) {
            return Some(i);
        }
        if m.pages.len() >= MAX_PAGES {
            return None;
        }
        m.pages.push(Page { key, regs, from, reached, buttons: Vec::new() });
        let i = m.pages.len() - 1;
        m.index.insert(key, i);
        q.push_back(i);
        Some(i)
    };
    // The disc's own start, then the menu keys.
    let mut starts: Vec<(Link, String)> = vec![(Link::JumpFP, "first play (the disc's start)".into())];
    if let Some(p) = n.entry(Dom::Vmgm, 2) {
        starts.push((Link::JumpVmgmPgc(p), "the title menu key".into()));
    }
    for &v in n.vts.keys() {
        for kind in [3u8, 7, 5, 4, 6] {
            if n.entry(Dom::Vtsm(v), kind).is_some() {
                starts.push((Link::JumpVtsm(v as u8, 0, kind), format!("the {} key in title set {v}", vm::menu_name(kind))));
            }
        }
    }
    let process = |m: &mut Map, q: &mut VecDeque<usize>, n: &mut Nav, d: &mut dyn Disc| {
        while let Some(i) = q.pop_front() {
            let (key, regs) = (m.pages[i].key, m.pages[i].regs.clone());
            let Some(cn) = n.cell_nav(d, key.dom, key.pgcn, key.cell) else { continue };
            let mut out = Vec::new();
            for b in &cn.highlight.buttons {
                let cmd = vm::decode(&b.cmd);
                let mut r = regs.clone();
                r.sprm[8] = (b.n as u16) << 10;
                let o = match vm::run(&[b.cmd], &mut r) {
                    None => Outcome { stop: Stop::Unresolved("the button's command does not link anywhere (it stays on the page)".into()), via: vec![] },
                    Some(l) => n.follow(d, key, At::Link(l), &mut r, Mode::Button),
                };
                // What it plays next, when it is played through (an intro title before the film, an extra
                // that returns to its menu).
                let then = match &o.stop {
                    Stop::Title { ttn, chapter, .. } => {
                        let t = n.title(*ttn).cloned();
                        t.and_then(|t| {
                            let (_, pgcn, cell) = n.enter_title(t.ttn, *chapter, &mut r.clone()).ok()?;
                            let mut r2 = r.clone();
                            Some(n.follow(d, Key { dom: Dom::Title(t.vts), pgcn, cell }, At::Post(Dom::Title(t.vts), pgcn), &mut r2, Mode::Button))
                        })
                    }
                    Stop::MenuVideo { dom, pgcn, .. } => {
                        let mut r2 = r.clone();
                        Some(n.follow(d, Key { dom: *dom, pgcn: *pgcn, cell: 1 }, At::Post(*dom, *pgcn), &mut r2, Mode::Button))
                    }
                    _ => None,
                };
                let then = then.filter(|t| matches!(t.stop, Stop::Title { .. } | Stop::MenuVideo { .. }));
                if let Stop::Page(k, pr) = &o.stop {
                    add(m, q, *k, pr.clone(), Some((i, b.n)), String::new());
                }
                out.push((b.clone(), Some(cmd), o, then));
            }
            m.pages[i].buttons = out;
        }
    };
    for (link, why) in starts {
        let mut r = Regs::default();
        let o = n.follow(d, Key { dom: Dom::FirstPlay, pgcn: 0, cell: 1 }, At::Link(link), &mut r, Mode::Explore);
        match &o.stop {
            Stop::Page(k, pr) => {
                add(&mut m, &mut queue, *k, pr.clone(), None, why);
            }
            other if why.starts_with("first play") => m.notes.push(format!("From the disc's start: {}", describe_stop(other))),
            _ => {}
        }
        process(&mut m, &mut queue, n, d);
    }
    // Menu cells with buttons that no path reached.
    let mut doms: Vec<Dom> = vec![Dom::Vmgm];
    doms.extend(n.vts.keys().map(|&v| Dom::Vtsm(v)));
    for dom in doms {
        let count = dom.vob().and_then(|v| n.menus(v)).map_or(0, |l| l.pgcs.len());
        for p in 1..=count as u16 {
            let cells = n.pgc(dom, p).map_or(0, |g| g.cells.len());
            for c in 1..=cells as u8 {
                let key = Key { dom, pgcn: p, cell: c };
                if !m.index.contains_key(&key) && n.has_buttons(d, dom, p, c) {
                    let mut r = Regs::default();
                    if c == 1 {
                        vm::run(&n.pgc(dom, p).map(|g| g.pre.clone()).unwrap_or_default(), &mut r);
                    }
                    add(&mut m, &mut queue, key, r, None, "not reached from the disc's start or a menu key (listed from the menu tables)".into());
                    process(&mut m, &mut queue, n, d);
                }
            }
        }
    }
    if m.pages.len() >= MAX_PAGES {
        m.notes.push(format!("Stopped following at {MAX_PAGES} pages."));
    }
    m
}

fn describe_stop(s: &Stop) -> String {
    match s {
        Stop::Page(k, _) => format!("{} PGC {} cell {}", k.dom, k.pgcn, k.cell),
        Stop::Title { ttn, chapter, pgcn, angle, .. } => {
            format!("title {ttn} chapter {chapter} (PGC {pgcn}{})", if *angle > 1 { format!(", angle {angle}") } else { String::new() })
        }
        Stop::MenuVideo { dom, pgcn, seconds } => format!("menu video {dom} PGC {pgcn} ({seconds:.0} s)"),
        Stop::Exit => "exit (stop)".into(),
        Stop::Unresolved(w) => format!("unresolved: {w}"),
    }
}

/// A button's target as JSON, with what plays after it when that is another title or page.
fn target_json(o: &Outcome, then: Option<&Outcome>, m: &Map, n: &Nav, num: &[usize]) -> Value {
    let mut t = target_only(o, m, n, num);
    if let Some(th) = then {
        let same = matches!((&o.stop, &th.stop), (Stop::Title { ttn: a, .. }, Stop::Title { ttn: b, .. }) if a == b);
        if !same && !matches!(th.stop, Stop::Exit) {
            let mut j = target_only(th, m, n, num);
            if let Some(o) = j.as_object_mut() {
                o.remove("via");
                o.remove("note");
            }
            t["then"] = j;
        }
    }
    t
}

fn target_only(o: &Outcome, m: &Map, n: &Nav, num: &[usize]) -> Value {
    let mut t = match &o.stop {
        Stop::Page(k, _) => match m.index.get(k) {
            Some(&i) => json!({"page": num[i]}),
            None => json!({"unresolved": format!("a menu page not listed ({} PGC {} cell {}; past the page limit)", k.dom, k.pgcn, k.cell)}),
        },
        Stop::Title { ttn, chapter, pgcn, seconds, angle } => {
            let pgcs = n.title_pgcs(*ttn);
            let mut t = json!({"dvd_title": ttn});
            if *chapter > 1 {
                t["chapter"] = json!(chapter);
            }
            if pgcs.len() > 1 {
                // MakeMKV lists each PGC of such a title as an entry of its own, with this length.
                t["pgc"] = json!(pgcn);
            }
            t["length_s"] = json!((*seconds).round() as i64);
            if n.title(*ttn).is_some_and(|x| x.angles > 1) {
                t["angle"] = json!(angle);
            }
            t
        }
        Stop::MenuVideo { dom, pgcn, seconds } => json!({"menu_video": format!("{dom} PGC {pgcn}"), "length_s": (*seconds).round() as i64,
            "note": "video kept in the menus, not a title: MakeMKV does not rip it"}),
        Stop::Exit => json!({"exit": true}),
        Stop::Unresolved(w) => json!({"unresolved": w}),
    };
    if !o.via.is_empty() {
        t["via"] = json!(o.via);
    }
    t
}

// ---------------------------------------------------------------- pictures

/// A page drawn: the clean picture (for OCR) and the annotated one, both at the coded size; display size.
pub struct Drawn {
    pub clean: image::RgbImage,
    pub marked: image::RgbImage,
    pub display: (u32, u32),
    pub notes: Vec<String>,
}

fn ffmpeg_frame(vob: &[u8], offset_s: f64) -> anyhow::Result<Option<image::RgbImage>> {
    let dir = tempfile::tempdir()?;
    let input = dir.path().join("page.vob");
    std::fs::write(&input, vob)?;
    for off in [offset_s, 0.0] {
        let out = dir.path().join("frame.png");
        let mut c = std::process::Command::new("ffmpeg");
        c.args(["-hide_banner", "-v", "error", "-f", "mpeg", "-i"]).arg(&input);
        c.args(["-ss", &format!("{off:.3}"), "-map", "0:v:0", "-frames:v", "1", "-y"]).arg(&out);
        crate::util::run(&mut c, Some(Duration::from_secs(60)))?;
        if out.is_file() {
            return Ok(Some(image::open(&out)?.into_rgb8()));
        }
        if off == 0.0 {
            break;
        }
    }
    Ok(None)
}

/// Which subpicture stream the page's highlight is in.
fn spu_stream(pgc: &Pgc, wide: bool) -> u8 {
    let w = pgc.subp[0];
    if w & 0x8000_0000 != 0 {
        (if wide { (w >> 16) & 0x1f } else { (w >> 24) & 0x1f }) as u8
    } else {
        0
    }
}

fn blend(px: &mut image::Rgb<u8>, c: [u8; 3], alpha: u8) {
    if alpha == 0 {
        return;
    }
    let a = alpha as u32 * 17; // 0-15 to 0-255
    for (p, &c) in px.0.iter_mut().zip(&c) {
        *p = ((*p as u32 * (255 - a) + c as u32 * a) / 255) as u8;
    }
}

/// 3x5 digits, rows top to bottom, 3 bits each.
const DIGITS: [[u8; 5]; 10] = [
    [7, 5, 5, 5, 7],
    [2, 6, 2, 2, 7],
    [7, 1, 7, 4, 7],
    [7, 1, 3, 1, 7],
    [5, 5, 7, 1, 1],
    [7, 4, 7, 1, 7],
    [7, 4, 7, 5, 7],
    [7, 1, 1, 1, 1],
    [7, 5, 7, 5, 7],
    [7, 5, 7, 1, 7],
];

fn rect(img: &mut image::RgbImage, x0: i64, y0: i64, x1: i64, y1: i64, c: [u8; 3]) {
    let (w, h) = (img.width() as i64, img.height() as i64);
    for y in y0.max(0)..=y1.min(h - 1) {
        for x in x0.max(0)..=x1.min(w - 1) {
            img.put_pixel(x as u32, y as u32, image::Rgb(c));
        }
    }
}

/// Draw `n` with its top-left at (x, y): white digits on a black box, `s` pixels a dot wide and `sy` high.
fn label(img: &mut image::RgbImage, n: u32, x: i64, y: i64, s: i64, sy: i64) {
    let digits: Vec<usize> = n.to_string().bytes().map(|b| (b - b'0') as usize).collect();
    let w = digits.len() as i64 * 4 * s + s;
    rect(img, x, y, x + w - 1, y + 7 * sy - 1, [0, 0, 0]);
    for (k, &dg) in digits.iter().enumerate() {
        for (row, bits) in DIGITS[dg].iter().enumerate() {
            for col in 0..3 {
                if bits >> (2 - col) & 1 == 1 {
                    let px = x + s + k as i64 * 4 * s + col * s;
                    let py = y + sy + row as i64 * sy;
                    rect(img, px, py, px + s - 1, py + sy - 1, [255, 255, 0]);
                }
            }
        }
    }
}

const OUTLINE: [[u8; 3]; 2] = [[255, 255, 0], [0, 255, 255]];

/// Draw a page: frame, subpicture, highlights, outlines and numbers.
pub fn draw(d: &mut dyn Disc, n: &mut Nav, key: Key) -> anyhow::Result<Drawn> {
    let vob = key.dom.vob().context("not a menu")?;
    let ifo = n.ifo_of(vob).context("no IFO")?.clone();
    let pgc = n.pgc(key.dom, key.pgcn).context("no PGC")?.clone();
    let cell = pgc.cells.get(key.cell as usize - 1).context("no cell")?.clone();
    let cn = n.cell_nav(d, key.dom, key.pgcn, key.cell).context("no buttons")?;
    let (w, h) = (ifo.menu_width, ifo.menu_height);
    let mut notes = Vec::new();
    let end = cell.last_sector.min(cn.vobu_sector + FRAME_WINDOW);
    let start = cell.first_sector.max(end.saturating_sub(SPU_WINDOW));
    let data = d.menu(vob, start, (end - start + 1) as usize)?;
    let frame_at = ((cn.vobu_sector - start) as usize * SECTOR).min(data.len());
    let offset = cn.at_ptm.saturating_sub(cn.vobu_s_ptm) as f64 / 90000.0;
    let mut img = match ffmpeg_frame(&data[frame_at..], offset)? {
        Some(f) if f.width() == w && f.height() == h => f,
        Some(f) => image::imageops::resize(&f, w, h, image::imageops::FilterType::Triangle),
        None => {
            notes.push("no video frame could be decoded: drawn on black".into());
            image::RgbImage::new(w, h)
        }
    };
    // Subpicture units in the window, by stream.
    let mut streams: BTreeMap<u8, nav::SpuCollector> = BTreeMap::new();
    for sec in data.chunks(SECTOR) {
        for p in nav::packets(sec) {
            if p.stream == 0xBD && let Some((&sub, rest)) = p.payload.split_first() && (0x20..0x40).contains(&sub) {
                streams.entry(sub - 0x20).or_default().push(p.pts, rest);
            }
        }
    }
    let want = spu_stream(&pgc, ifo.menu_wide);
    let units = streams.get(&want).filter(|c| !c.units.is_empty()).or_else(|| streams.values().find(|c| !c.units.is_empty()));
    let tol = 45_000; // half a second
    let spu = units.and_then(|c| {
        let before = c.units.iter().filter(|u| u.0 <= cn.at_ptm + tol).max_by_key(|u| u.0);
        before.or_else(|| c.units.iter().min_by_key(|u| u.0)).and_then(|(pts, b)| nav::decode_spu(*pts, b))
    });
    if spu.is_none() {
        notes.push("no subpicture (highlight layer) found for this page".into());
    }
    let palette: Vec<[u8; 3]> = pgc.palette.iter().map(|&c| nav::ycrcb_rgb(c)).collect();
    let mut clean = img.clone();
    if let Some(s) = &spu {
        for yy in 0..s.h as u32 {
            for xx in 0..s.w as u32 {
                let (x, y) = (s.x as u32 + xx, s.y as u32 + yy);
                if x >= w || y >= h {
                    continue;
                }
                let code = s.pixels[(yy * s.w as u32 + xx) as usize] as usize;
                let btn = cn.highlight.buttons.iter().find(|b| {
                    let [x0, y0, x1, y1] = b.rect;
                    x >= x0 as u32 && x <= x1 as u32 && y >= y0 as u32 && y <= y1 as u32
                });
                blend(clean.get_pixel_mut(x, y), palette[s.color[code] as usize & 15], s.alpha[code]);
                let (col, alpha) = match btn.filter(|b| b.color > 0) {
                    Some(b) => {
                        let (c, a) = nav::color_set(cn.highlight.colors[(b.color as usize - 1).min(2)][0]);
                        (c[code], a[code])
                    }
                    None => (s.color[code], s.alpha[code]),
                };
                blend(img.get_pixel_mut(x, y), palette[col as usize & 15], alpha);
            }
        }
    }
    let sy = if h >= 480 { 3 } else { 2 };
    let s = sy; // dots are drawn square on the coded picture
    for (k, b) in cn.highlight.buttons.iter().enumerate() {
        let [x0, y0, x1, y1] = b.rect.map(|v| v as i64);
        let c = OUTLINE[k % 2];
        for t in 0..2 {
            rect(&mut img, x0 - 1 - t, y0 - 1 - t, x1 + 1 + t, y0 - 1 - t, c);
            rect(&mut img, x0 - 1 - t, y1 + 1 + t, x1 + 1 + t, y1 + 1 + t, c);
            rect(&mut img, x0 - 1 - t, y0 - 1 - t, x0 - 1 - t, y1 + 1 + t, c);
            rect(&mut img, x1 + 1 + t, y0 - 1 - t, x1 + 1 + t, y1 + 1 + t, c);
        }
        let lw = b.n.to_string().len() as i64 * 4 * s + s;
        let lx = if x0 - 3 - lw >= 0 { x0 - 3 - lw } else { x0 };
        label(&mut img, b.n as u32, lx, y0.max(0), s, sy);
    }
    let dh = h * if h < 400 { 2 } else { 1 };
    let dw = if ifo.menu_wide { dh * 16 / 9 } else { dh * 4 / 3 };
    Ok(Drawn { clean, marked: img, display: (dw, dh), notes })
}

/// The picture at `width` px wide (display aspect) as base64 JPEG.
pub fn jpeg(img: &image::RgbImage, display: (u32, u32), width: u32) -> anyhow::Result<Vec<u8>> {
    let hh = (width as f64 * display.1 as f64 / display.0 as f64).round() as u32;
    let small = image::imageops::resize(img, width, hh, image::imageops::FilterType::CatmullRom);
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 82).encode_image(&small)?;
    Ok(out)
}

/// OCR lines of the clean picture: (text, box in coded pixels).
fn read_text(drawn: &Drawn) -> anyhow::Result<Vec<(String, [f64; 4])>> {
    let (cw, ch) = drawn.clean.dimensions();
    let (dw, dh) = (drawn.display.0 * 3 / 2, drawn.display.1 * 3 / 2);
    let big = image::imageops::resize(&drawn.clean, dw, dh, image::imageops::FilterType::CatmullRom);
    let engine = crate::media::ocr_engine()?;
    let lines = engine.read_boxes(&big, 1280)?;
    let (sx, sy) = (cw as f64 / dw as f64, ch as f64 / dh as f64);
    Ok(lines
        .into_iter()
        .filter(|(_, s, _)| *s >= crate::media::OCR_MIN_SCORE)
        .map(|(t, _, b)| (t, [b[0] * sx, b[1] * sy, b[2] * sx, b[3] * sy]))
        .collect())
}

/// The text of each button: lines inside its rectangle, else lines on its row.
fn button_text(b: &nav::Button, lines: &[(String, [f64; 4])], used_inside: &mut HashSet<usize>) -> (Vec<String>, bool) {
    let [x0, y0, x1, y1] = b.rect.map(|v| v as f64);
    let inside: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, (_, bx))| {
            let (cx, cy) = ((bx[0] + bx[2]) / 2.0, (bx[1] + bx[3]) / 2.0);
            cx >= x0 - 4.0 && cx <= x1 + 4.0 && cy >= y0 - 4.0 && cy <= y1 + 4.0
        })
        .map(|(i, _)| i)
        .collect();
    if !inside.is_empty() {
        used_inside.extend(&inside);
        return (inside.iter().map(|&i| lines[i].0.clone()).collect(), true);
    }
    // A button that is only a marker or a picture beside its text: the nearest lines on its row, on one side.
    let gap = |bx: &[f64; 4]| if bx[0] > x1 { bx[0] - x1 } else if bx[2] < x0 { x0 - bx[2] } else { 0.0 };
    let row: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, (_, bx))| {
            let cy = (bx[1] + bx[3]) / 2.0;
            cy >= y0 - 2.0 && cy <= y1 + 2.0
        })
        .map(|(i, _)| i)
        .collect();
    let Some(&near) = row.iter().min_by(|&&a, &&b| gap(&lines[a].1).partial_cmp(&gap(&lines[b].1)).unwrap()) else {
        return (vec![], false);
    };
    if gap(&lines[near].1) > 80.0 {
        return (vec![], false); // nothing written next to it: a hidden button, or one that is a picture only
    }
    let right = lines[near].1[0] > x1;
    let limit = gap(&lines[near].1) + 40.0;
    let mut pick: Vec<usize> = row.into_iter().filter(|&i| (lines[i].1[0] > x1) == right && gap(&lines[i].1) <= limit).collect();
    pick.sort_by(|&a, &b| lines[a].1[1].partial_cmp(&lines[b].1[1]).unwrap());
    (pick.iter().map(|&i| lines[i].0.clone()).collect(), false)
}

// ---------------------------------------------------------------- the tool

/// Options of one menus call.
pub struct Opts {
    /// Draw (and OCR) only these pages (1-based); None = all.
    pub pages: Option<Vec<usize>>,
    pub images: bool,
    pub ocr: bool,
    pub width: u32,
}

/// Read a disc's menus: the JSON, and each drawn page's JPEG by page number.
pub fn read(d: &mut dyn Disc, o: &Opts) -> anyhow::Result<(Value, BTreeMap<usize, Vec<u8>>)> {
    let mut n = Nav::load(d)?;
    let mut langs: Vec<Value> = Vec::new();
    let vobs: Vec<u32> = std::iter::once(0).chain(n.vts.keys().copied()).collect();
    let mut any_menu = false;
    for &v in &vobs {
        let Some(ifo) = n.ifo_of(v) else { continue };
        let with_cells = ifo.menus.iter().any(|l| l.pgcs.iter().any(|p| !p.pgc.cells.is_empty()));
        any_menu |= with_cells;
        if ifo.menus.len() > 1 {
            langs.push(json!({"menus": if v == 0 { "VMGM".to_string() } else { format!("VTSM {v}") },
                "languages": ifo.menus.iter().map(|l| l.lang.clone()).collect::<Vec<_>>(),
                "used": n.menus(v).map(|l| l.lang.clone())}));
        }
    }
    let titles: Vec<Value> = n
        .vmg
        .titles
        .iter()
        .map(|t| {
            let pgcs = n.title_pgcs(t.ttn);
            let mut j = json!({"dvd_title": t.ttn, "vts": t.vts, "vts_title": t.vts_ttn, "chapters": t.chapters});
            if pgcs.len() > 1 {
                j["pgcs"] = json!(pgcs.iter().map(|(p, s)| json!({"pgc": p, "length_s": s.round() as i64})).collect::<Vec<_>>());
            } else {
                j["length_s"] = json!(pgcs.first().map_or(0, |p| p.1.round() as i64));
            }
            if t.angles > 1 {
                j["angles"] = json!(t.angles);
            }
            j
        })
        .collect();
    if !any_menu {
        return Ok((
            json!({"menus": false, "pages": [], "titles": titles,
                "note": "This disc has no menus: no menu program chain in VIDEO_TS.IFO or any title set plays any video (a home-made or authoring-tool disc that starts playing at once). Name its titles from the titles themselves."}),
            BTreeMap::new(),
        ));
    }
    let m = map(d, &mut n);
    // Galleries: in a PGC with many pages, the pages after the first with few buttons that lead nowhere new
    // (only to other pages, or to titles an earlier page already offers: a still with a "play movie" button).
    let target_key = |o: &Outcome| match &o.stop {
        Stop::Title { ttn, chapter, pgcn, angle, .. } => Some(format!("t{ttn}/{chapter}/{pgcn}/{angle}")),
        Stop::MenuVideo { dom, pgcn, .. } => Some(format!("m{dom}/{pgcn}")),
        _ => None,
    };
    let mut per_pgc: HashMap<(Dom, u16), usize> = HashMap::new();
    for p in &m.pages {
        *per_pgc.entry((p.key.dom, p.key.pgcn)).or_default() += 1;
    }
    let mut first_seen: HashSet<(Dom, u16)> = HashSet::new();
    let mut offered: HashSet<String> = HashSet::new();
    let collapsed: Vec<bool> = m
        .pages
        .iter()
        .map(|p| {
            let g = (p.key.dom, p.key.pgcn);
            let first = first_seen.insert(g);
            let mut new = false;
            for b in &p.buttons {
                if let Some(k) = target_key(&b.2) {
                    new |= offered.insert(k);
                }
            }
            per_pgc[&g] >= GALLERY_PAGES && !first && !new && p.buttons.len() <= GALLERY_BUTTONS
        })
        .collect();
    // Page numbers: full pages in the order found, then the gallery pages.
    let order: Vec<usize> = (0..m.pages.len()).filter(|&i| !collapsed[i]).chain((0..m.pages.len()).filter(|&i| collapsed[i])).collect();
    let mut num = vec![0usize; m.pages.len()];
    for (k, &i) in order.iter().enumerate() {
        num[i] = k + 1;
    }
    let mut pages = Vec::new();
    let mut images = BTreeMap::new();
    let mut by_title: BTreeMap<u32, Vec<Value>> = BTreeMap::new();
    let mut drawn = 0usize;
    let mut galleries: BTreeMap<(Dom, u16), Vec<usize>> = BTreeMap::new();
    for &i in &order {
        let p = &m.pages[i];
        let page_no = num[i];
        let asked = o.pages.as_ref().is_some_and(|l| l.contains(&page_no));
        let vob = p.key.dom.vob().unwrap_or(0);
        let lu = n.menus(vob);
        let mp = lu.and_then(|l| l.pgcs.get(p.key.pgcn as usize - 1));
        let pgc = n.pgc(p.key.dom, p.key.pgcn).cloned().unwrap_or_default();
        let cell = pgc.cells.get(p.key.cell as usize - 1);
        let reached = match p.from {
            Some((j, b)) => format!("page {} button {b}", num[j]),
            None => p.reached.clone(),
        };
        let mut page = json!({
            "page": page_no,
            "where": format!("{} ({}) PGC {} cell {}", p.key.dom, if vob == 0 { "VIDEO_TS.VOB".to_string() } else { format!("VTS_{vob:02}_0.VOB") }, p.key.pgcn, p.key.cell),
            "language": lu.map(|l| l.lang.clone()),
            "menu": mp.filter(|m| m.entry).and_then(|m| ifo::menu_kind(m.kind)),
            "reached_from": reached,
            "motion": cell.is_some_and(|c| c.seconds >= 1.0),
        });
        if collapsed[i] && !asked {
            galleries.entry((p.key.dom, p.key.pgcn)).or_default().push(page_no);
            continue;
        }
        let want = match &o.pages {
            Some(l) => l.contains(&page_no),
            None => drawn < MAX_DRAWN,
        };
        let mut lines: Vec<(String, [f64; 4])> = Vec::new();
        let mut notes: Vec<String> = Vec::new();
        if want && (o.images || o.ocr) {
            drawn += 1;
            match draw(d, &mut n, p.key) {
                Ok(dr) => {
                    notes.extend(dr.notes.iter().cloned());
                    if o.ocr {
                        match read_text(&dr) {
                            Ok(l) => lines = l,
                            Err(e) => notes.push(format!("OCR failed: {e:#}")),
                        }
                    }
                    if o.images {
                        images.insert(page_no, jpeg(&dr.marked, dr.display, o.width)?);
                    }
                }
                Err(e) => notes.push(format!("could not draw the page: {e:#}")),
            }
        } else if !want && (o.images || o.ocr) {
            notes.push(format!("not drawn (only the first {MAX_DRAWN} pages are, unless `pages` names them)"));
        }
        let mut used = HashSet::new();
        let mut buttons = Vec::new();
        for (b, cmd, out, then) in &p.buttons {
            let mut bj = json!({"button": b.n, "rect": b.rect});
            if want && o.ocr {
                let (t, inside) = button_text(b, &lines, &mut used);
                bj[if inside { "text" } else { "text_beside" }] = json!(t.join(" "));
            }
            if b.auto {
                bj["auto_action"] = json!(true);
            }
            bj["command"] = json!(cmd.as_ref().map(|c| c.to_string()));
            bj["target"] = target_json(out, then.as_ref(), &m, &n, &num);
            if let Stop::Title { ttn, .. } = &out.stop {
                let mut e = json!({"page": page_no, "button": b.n});
                for k in ["chapter", "pgc", "angle", "length_s"] {
                    if let Some(v) = bj["target"].get(k) {
                        e[k] = v.clone();
                    }
                }
                if let Some(t) = bj.get("text").or_else(|| bj.get("text_beside")).filter(|t| t.as_str().is_some_and(|s| !s.is_empty())) {
                    e["text"] = t.clone();
                }
                by_title.entry(*ttn).or_default().push(e);
            }
            buttons.push(bj);
        }
        page["buttons"] = json!(buttons);
        if want && o.ocr {
            page["text"] = json!(lines.iter().map(|l| l.0.clone()).collect::<Vec<_>>());
        }
        if !notes.is_empty() {
            page["notes"] = json!(notes);
        }
        pages.push(page);
    }
    let mut res = json!({"menus": true, "pages": pages, "titles": titles});
    if !galleries.is_empty() {
        let first = |g: &(Dom, u16)| m.pages.iter().position(|p| (p.key.dom, p.key.pgcn) == *g).map(|i| num[i]);
        res["galleries"] = json!(galleries
            .iter()
            .map(|(g, v)| json!({"where": format!("{} PGC {}", g.0, g.1), "first_page": first(g), "more_pages": v}))
            .collect::<Vec<_>>());
        res["galleries_note"] = json!("A gallery is a PGC with many pages with a few buttons that lead to nothing new (stills, text pages): only its first page is listed in full; `pages` draws any of the others.");
    }
    res["buttons_by_title"] = json!(by_title.iter().map(|(t, v)| json!({"dvd_title": t, "buttons": v})).collect::<Vec<_>>());
    if !langs.is_empty() {
        res["menu_languages"] = json!(langs);
    }
    let mut notes = m.notes.clone();
    if m.pages.is_empty() {
        notes.push("The disc has menu video but no menu cell with buttons was found.".into());
    }
    if !notes.is_empty() {
        res["notes"] = json!(notes);
    }
    Ok((res, images))
}

fn opts(a: &Value) -> anyhow::Result<Opts> {
    let width = match a.get("width") {
        None | Some(Value::Null) => DEFAULT_WIDTH,
        Some(v) => v.as_u64().ok_or_else(|| anyhow!("`width` is not a number"))? as u32,
    };
    if !(240..=960).contains(&width) {
        return refuse("width must be 240-960 px");
    }
    let pages = match a.get("pages") {
        None | Some(Value::Null) => None,
        Some(Value::Array(v)) => Some(v.iter().map(|x| x.as_u64().map(|n| n as usize).ok_or_else(|| anyhow!("`pages` lists page numbers"))).collect::<anyhow::Result<_>>()?),
        Some(_) => return refuse("`pages` is a list of page numbers"),
    };
    let flag = |k: &str| a.get(k).and_then(Value::as_bool).unwrap_or(true);
    Ok(Opts { pages, images: flag("images"), ocr: flag("ocr"), width })
}

/// The `menus` op: {"capture", "pages"?: [n], "images"?: bool, "ocr"?: bool, "width"?: px}. Each drawn page's
/// picture comes back as `image_jpeg_b64` on its page.
pub fn op(a: &Value) -> anyhow::Result<Value> {
    let Some(cap) = a.get("capture").and_then(Value::as_str) else { return refuse("give `capture` (a disc image folder name)") };
    let o = opts(a)?;
    let t0 = std::time::Instant::now();
    let ds = ops::DiscSource::new(cap)?;
    if ds.kind != ops::DiscKind::Dvd {
        return bluray(cap);
    }
    let mut r = dvdread::Reader::spawn(&ds.image, &ds.env)?;
    let (mut res, images) = read(&mut r, &o)?;
    res["capture"] = json!(cap);
    res["seconds"] = json!((t0.elapsed().as_secs_f64() * 10.0).round() / 10.0);
    for p in res["pages"].as_array_mut().into_iter().flatten() {
        if let Some(jpg) = p["page"].as_u64().and_then(|n| images.get(&(n as usize))) {
            p["image_jpeg_b64"] = json!(base64::engine::general_purpose::STANDARD.encode(jpg));
        }
    }
    Ok(res)
}

/// A Blu-ray capture: which kind of program runs its menus (index.bdmv, and where the first-playback and
/// top-menu movie objects lead), and the HDMV menu pages with where each button goes. Read from the backup
/// folder (decrypted clips) when there is one, else from disc.iso (navigation only: its clips are encrypted).
fn bluray(cap: &str) -> anyhow::Result<Value> {
    let dir = ops::capture_dir(cap)?;
    let mut disc = if dir.join("backup/BDMV").is_dir() {
        bluray::Bd::open(&dir.join("backup"))?
    } else if dir.join("disc.iso").is_file() {
        bluray::Bd::open_iso(&dir.join("disc.iso"))?
    } else {
        return refuse(format!("{cap:?} is a Blu-ray capture without disc.iso or a backup folder; its menus cannot be read"));
    };
    Ok(bluray::answer(cap, &mut disc))
}

/// A disc that records the single sectors read from it (the page search's NAV packs), for fixtures.
struct Recorder<'a> {
    inner: &'a mut dyn Disc,
    got: dvdread::Memory,
}

impl Disc for Recorder<'_> {
    fn ifo(&mut self, n: u32) -> anyhow::Result<Option<Vec<u8>>> {
        let r = self.inner.ifo(n)?;
        if let Some(b) = &r {
            self.got.ifos.insert(n, b.clone());
        }
        Ok(r)
    }

    fn menu(&mut self, n: u32, sector: u32, count: usize) -> anyhow::Result<Vec<u8>> {
        let r = self.inner.menu(n, sector, count)?;
        if count == 1 && r.len() == SECTOR && nav::pci(&r).is_some() {
            self.got.sectors.insert((n, sector), r.clone());
        }
        Ok(r)
    }
}

/// The bytes of a NAV pack a fixture keeps: the pack header, PCI and the start of the DSI (VOBU_EA).
const FIXTURE_NAV_BYTES: usize = 1152;

/// Write a Memory disc as one fixture file: records of kind (b'I' IFO, b'N' NAV pack), two u32 (title set,
/// sector), a u32 length and the bytes; NAV packs cut to FIXTURE_NAV_BYTES.
pub fn save_fixture(m: &dvdread::Memory, path: &Path) -> anyhow::Result<()> {
    let mut out = Vec::new();
    let mut rec = |kind: u8, a: u32, b: u32, data: &[u8]| {
        out.push(kind);
        out.extend_from_slice(&a.to_le_bytes());
        out.extend_from_slice(&b.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
    };
    for (n, b) in &m.ifos {
        rec(b'I', *n, 0, b);
    }
    for ((v, s), b) in &m.sectors {
        rec(b'N', *v, *s, &b[..b.len().min(FIXTURE_NAV_BYTES)]);
    }
    std::fs::write(path, out)?;
    Ok(())
}

/// Read a fixture file back (NAV packs padded to a sector again).
pub fn load_fixture(path: &Path) -> anyhow::Result<dvdread::Memory> {
    let d = std::fs::read(path).with_context(|| format!("{}", path.display()))?;
    let mut m = dvdread::Memory::default();
    let mut at = 0usize;
    while at + 13 <= d.len() {
        let u = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap());
        let (kind, a, b, len) = (d[at], u(at + 1), u(at + 5), u(at + 9) as usize);
        let body = d.get(at + 13..at + 13 + len).context("fixture cut short")?.to_vec();
        at += 13 + len;
        match kind {
            b'I' => {
                m.ifos.insert(a, body);
            }
            b'N' => {
                let mut sec = body;
                sec.resize(SECTOR, 0);
                m.sectors.insert((a, b), sec);
            }
            _ => anyhow::bail!("bad fixture record {kind}"),
        }
    }
    Ok(m)
}

/// `disc-ripper menus ...` (see the module comment).
pub fn cli(args: &[String]) -> anyhow::Result<()> {
    let usage = "menus show CAPTURE OUTDIR | map ISO|FIXTURE | dump ISO|FIXTURE [DOMAIN] | fixture ISO OUT.fixture | serve ISO | bluray-dump DIR | bluray-trace DIR";
    match args {
        [c, src, rest @ ..] if c == "dump" => {
            let p = Path::new(src);
            let mut disc: Box<dyn Disc> = if p.extension().is_some_and(|e| e == "fixture") {
                Box::new(load_fixture(p)?)
            } else {
                let env: Vec<(String, String)> = std::env::var("DVDCSS_CACHE").map(|v| vec![("DVDCSS_CACHE".into(), v)]).unwrap_or_default();
                Box::new(dvdread::Reader::spawn(p, &env)?)
            };
            let n = Nav::load(disc.as_mut())?;
            let want = rest.first().map(String::as_str);
            for t in &n.vmg.titles {
                println!("title {} = VTS {} title {} ({} chapters, {} angles)", t.ttn, t.vts, t.vts_ttn, t.chapters, t.angles);
            }
            let mut doms: Vec<Dom> = vec![Dom::FirstPlay, Dom::Vmgm];
            for &v in n.vts.keys() {
                doms.push(Dom::Vtsm(v));
                doms.push(Dom::Title(v));
            }
            for dom in doms {
                if want.is_some_and(|w| w != dom.to_string()) {
                    continue;
                }
                let count = match dom {
                    Dom::FirstPlay => 1,
                    Dom::Vmgm | Dom::Vtsm(_) => dom.vob().and_then(|v| n.menus(v)).map_or(0, |l| l.pgcs.len()),
                    Dom::Title(v) => n.vts[&v].title_pgcs.len(),
                };
                for p in 1..=count as u16 {
                    let Some(g) = n.pgc(dom, if dom == Dom::FirstPlay { 0 } else { p }) else { continue };
                    println!("{dom} PGC {p}: {:.1} s, {} cells, programs {:?}, next {} prev {} goup {}", g.seconds, g.cells.len(), g.programs, g.next, g.prev, g.goup);
                    for (k, c) in g.pre.iter().enumerate() {
                        println!("  pre {:>2}: {}", k + 1, vm::decode(c));
                    }
                    for (k, c) in g.post.iter().enumerate() {
                        println!("  post {:>2}: {}", k + 1, vm::decode(c));
                    }
                    for (k, c) in g.cell_cmds.iter().enumerate() {
                        println!("  cell {:>2}: {}", k + 1, vm::decode(c));
                    }
                }
            }
            Ok(())
        }
        [c, src] if c == "map" => {
            let p = Path::new(src);
            let lines = if p.extension().is_some_and(|e| e == "fixture") {
                summary(&mut load_fixture(p)?)?
            } else {
                let env: Vec<(String, String)> = std::env::var("DVDCSS_CACHE").map(|v| vec![("DVDCSS_CACHE".into(), v)]).unwrap_or_default();
                summary(&mut dvdread::Reader::spawn(p, &env)?)?
            };
            println!("{}", lines.join("\n"));
            Ok(())
        }
        [c, dir] if c == "bluray-dump" => bluray::dump(Path::new(dir)),
        [c, dir] if c == "bluray-trace" => bluray::trace(Path::new(dir)),
        [c, iso] if c == "serve" => dvdread::serve(Path::new(iso)),
        [c, cap, out] if c == "show" => {
            let mut a = json!({"capture": cap});
            a["images"] = json!(true);
            let res = op(&a)?;
            let out = Path::new(out);
            std::fs::create_dir_all(out)?;
            let mut res = res;
            for p in res["pages"].as_array_mut().into_iter().flatten() {
                if let Some(b) = p.as_object_mut().and_then(|o| o.remove("image_jpeg_b64")) {
                    let f = format!("page-{:02}.jpg", p["page"].as_u64().unwrap_or(0));
                    std::fs::write(out.join(&f), base64::engine::general_purpose::STANDARD.decode(b.as_str().unwrap_or(""))?)?;
                    p["image"] = json!(f);
                }
            }
            std::fs::write(out.join("menus.json"), serde_json::to_string_pretty(&res)?)?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(())
        }
        [c, iso, out] if c == "fixture" => {
            let env: Vec<(String, String)> = std::env::var("DVDCSS_CACHE").map(|v| vec![("DVDCSS_CACHE".into(), v)]).unwrap_or_default();
            let mut r = dvdread::Reader::spawn(Path::new(iso), &env)?;
            let mut rec = Recorder { inner: &mut r, got: dvdread::Memory::default() };
            let mut n = Nav::load(&mut rec)?;
            let m = map(&mut rec, &mut n);
            save_fixture(&rec.got, Path::new(out))?;
            println!("{} pages; {} IFOs and {} NAV packs written", m.pages.len(), rec.got.ifos.len(), rec.got.sectors.len());
            Ok(())
        }
        _ => anyhow::bail!("usage: {usage}"),
    }
}

/// The page map of a disc as plain text lines (tests and the docs): one line per button.
pub fn summary(d: &mut dyn Disc) -> anyhow::Result<Vec<String>> {
    let mut n = Nav::load(d)?;
    let m = map(d, &mut n);
    let mut out = Vec::new();
    for (i, p) in m.pages.iter().enumerate() {
        let reached = p.from.map_or(p.reached.clone(), |(j, b)| format!("page {} button {b}", j + 1));
        out.push(format!("page {} = {} PGC {} cell {} ({reached})", i + 1, p.key.dom, p.key.pgcn, p.key.cell));
        let name = |o: &Outcome| match &o.stop {
            Stop::Page(k, _) => m.index.get(k).map_or("page ?".into(), |&j| format!("page {}", j + 1)),
            s => describe_stop(s),
        };
        for (b, cmd, o, then) in &p.buttons {
            let then = then.as_ref().map(|t| format!(", then {}", name(t))).unwrap_or_default();
            out.push(format!("  button {}: {} -> {}{then}", b.n, cmd.as_ref().map(|c| c.to_string()).unwrap_or_default(), name(o)));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> dvdread::Memory {
        load_fixture(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/menus").join(format!("{name}.fixture"))).unwrap()
    }

    const CW: &str = "STARWARS_CLONE_WARS_S2_DISC_4-20261218-0215";
    const DAD: &str = "DIE_ANOTHER_DAY_DISC2-20261221-2148";
    const BR: &str = "nolabel-20261221-1805";
    const GATTACA: &str = "DVD_VIDEO-20261221-0532";

    fn mapped(name: &str) -> (dvdread::Memory, Nav, Map) {
        let mut d = fixture(name);
        let mut n = Nav::load(&mut d).unwrap();
        let m = map(&mut d, &mut n);
        (d, n, m)
    }

    /// The titles a page's buttons play, in button order (None for a button that does not play a title).
    fn titles(p: &Page) -> Vec<Option<u32>> {
        p.buttons.iter().map(|b| if let Stop::Title { ttn, .. } = b.2.stop { Some(ttn) } else { None }).collect()
    }

    #[test]
    fn ifo_tables() {
        let mut d = fixture(DAD);
        let n = Nav::load(&mut d).unwrap();
        assert_eq!(n.vmg.titles.len(), 24);
        assert_eq!(n.vmg.title_sets, 16);
        let t2 = n.title(2).unwrap();
        assert_eq!((t2.vts, t2.vts_ttn, t2.chapters), (4, 1, 15));
        // Title 2 plays nine PGCs: seven segments, their play-all and a half-second return to the menu; MakeMKV
        // lists the eight long ones as entries of their own.
        let pgcs = n.title_pgcs(2);
        assert_eq!(pgcs.len(), 9);
        assert_eq!(pgcs[7].1.round(), 4906.0);
        assert_eq!(pgcs[0].1.round(), 690.0);
        assert_eq!(n.title(5).unwrap().angles, 5);
        let mut d = fixture(CW);
        let n = Nav::load(&mut d).unwrap();
        assert_eq!(n.vmg.titles.len(), 12);
        assert_eq!(n.menus(1).unwrap().lang, "en");
        assert!(!n.ifo_of(1).unwrap().menu_wide || n.ifo_of(1).unwrap().menu_height == 480);
    }

    #[test]
    fn nav_pack_buttons() {
        let mut d = fixture(BR);
        let mut n = Nav::load(&mut d).unwrap();
        let cn = n.cell_nav(&mut d, Dom::Vtsm(1), 1, 1).unwrap();
        let h = &cn.highlight;
        assert_eq!(h.buttons.len(), 4);
        assert_eq!(h.buttons[0].rect, [337, 179, 662, 230]);
        assert_eq!(vm::decode(&h.buttons[0].cmd).to_string(), "JumpSS VTSM vts 0 title 1 chapter menu");
        assert_eq!((h.buttons[0].down, h.buttons[1].up), (2, 1));
    }

    #[test]
    fn clone_wars_episode_and_extras_buttons() {
        let (_, _, m) = mapped(CW);
        assert_eq!(m.pages.len(), 4);
        let eps = m.pages.iter().find(|p| titles(p).contains(&Some(3))).unwrap();
        assert_eq!(titles(eps), vec![Some(3), Some(4), Some(5), Some(6), Some(7), Some(8), None]);
        let extras = m.pages.iter().find(|p| titles(p).contains(&Some(9))).unwrap();
        assert_eq!(titles(extras), vec![Some(9), Some(10), None]);
        // Play all on the root menu plays title 1 (the episodes joined).
        assert_eq!(titles(&m.pages[0])[0], Some(1));
    }

    #[test]
    fn die_another_day_extras_disc() {
        let (_, n, m) = mapped(DAD);
        assert_eq!(m.pages.len(), 270); // with its still galleries
        assert!(m.notes.is_empty());
        // Inside Die Another Day: play all is title 2's PGC 8, the segments its PGCs 1-7.
        let inside = m.pages.iter().find(|p| p.key == Key { dom: Dom::Vtsm(2), pgcn: 10, cell: 1 }).unwrap();
        let st: Vec<(u32, u16)> = inside.buttons.iter().filter_map(|b| if let Stop::Title { ttn, pgcn, .. } = b.2.stop { Some((ttn, pgcn)) } else { None }).collect();
        assert_eq!(st, vec![(2, 8), (2, 1), (2, 2), (2, 3), (2, 4), (2, 5), (2, 6), (2, 7)]);
        // The hovercraft chase multi-angle page: title 5, one angle per button.
        let angles = m.pages.iter().find(|p| p.key == Key { dom: Dom::Vtsm(2), pgcn: 16, cell: 1 }).unwrap();
        let a: Vec<(u32, u16)> = angles.buttons.iter().filter_map(|b| if let Stop::Title { ttn, angle, .. } = b.2.stop { Some((ttn, angle)) } else { None }).collect();
        assert_eq!(a, vec![(5, 1), (5, 2), (5, 3), (5, 4), (5, 5)]);
        // The main menu after the intro loops through a random transition (rnd) back to its pages.
        let main = m.pages.iter().find(|p| p.key == Key { dom: Dom::Vtsm(2), pgcn: 5, cell: 1 }).unwrap();
        assert!(main.buttons.iter().all(|b| matches!(b.2.stop, Stop::Page(..))), "{:?}", main.buttons.iter().map(|b| &b.2.stop).collect::<Vec<_>>());
        // The JSON lists the galleries in short.
        let (j, imgs) = {
            let mut d = fixture(DAD);
            read(&mut d, &Opts { pages: None, images: false, ocr: false, width: DEFAULT_WIDTH }).unwrap()
        };
        assert!(imgs.is_empty());
        let full = j["pages"].as_array().unwrap().len();
        let more: usize = j["galleries"].as_array().unwrap().iter().map(|g| g["more_pages"].as_array().unwrap().len()).sum();
        assert_eq!(full + more, 270);
        assert!(full < 40, "{full} full pages");
        let t2 = j["buttons_by_title"].as_array().unwrap().iter().find(|t| t["dvd_title"] == 2).unwrap();
        assert_eq!(t2["buttons"].as_array().unwrap().len(), 8);
        assert_eq!(n.title_pgcs(2).len(), 9);
    }

    #[test]
    fn blade_runner_chapter_menu() {
        let (_, _, m) = mapped(BR);
        let scenes = m.pages.iter().find(|p| p.key == Key { dom: Dom::Vtsm(1), pgcn: 4, cell: 1 }).unwrap();
        let ch: Vec<String> = scenes.buttons.iter().map(|b| describe_stop(&b.2.stop)).collect();
        assert_eq!(ch[0], "title 2 chapter 1 (PGC 2)"); // "start movie": a 17 s title before the film
        assert_eq!(ch[1], "title 1 chapter 3 (PGC 1)");
        assert_eq!(ch[11], "title 1 chapter 36 (PGC 1)"); // end credits
        assert!(matches!(scenes.buttons[10].2.stop, Stop::Page(k, _) if k.pgcn == 1));
    }

    #[test]
    fn gattaca_lost_scenes_are_menu_video() {
        let (_, _, m) = mapped(GATTACA);
        let lost = m.pages.iter().find(|p| p.key == Key { dom: Dom::Vtsm(1), pgcn: 8, cell: 2 }).unwrap();
        let mv: Vec<u16> = lost.buttons.iter().filter_map(|b| if let Stop::MenuVideo { dom: Dom::Vmgm, pgcn, .. } = b.2.stop { Some(pgcn) } else { None }).collect();
        assert_eq!(mv, vec![3, 4, 5, 6, 7, 8]);
        assert!(lost.buttons.last().is_some_and(|b| matches!(b.2.stop, Stop::Title { ttn: 1, .. })));
    }

    #[test]
    fn a_disc_without_menus() {
        let mut d = fixture(CW);
        // Clear every menu table pointer: what an authoring tool's disc that plays at once looks like.
        for (n, b) in d.ifos.iter_mut() {
            let at = if *n == 0 { 0xC8 } else { 0xD0 };
            b[at..at + 4].fill(0);
        }
        let (j, _) = read(&mut d, &Opts { pages: None, images: false, ocr: false, width: DEFAULT_WIDTH }).unwrap();
        assert_eq!(j["menus"], false);
        assert_eq!(j["pages"].as_array().unwrap().len(), 0);
        assert_eq!(j["titles"].as_array().unwrap().len(), 12);
    }

    #[test]
    fn fixture_round_trip() {
        let m = fixture(BR);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.fixture");
        save_fixture(&m, &p).unwrap();
        let back = load_fixture(&p).unwrap();
        assert_eq!(back.ifos, m.ifos);
        assert_eq!(back.sectors, m.sectors);
    }
}
