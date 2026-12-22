//! The parts of a DVD's IFO files that menus need: the title table, the menu and title program chains (PGCs)
//! with their commands, cells and palettes, and the menu video's attributes. Offsets are those of the DVD-Video
//! format (as libdvdread's ifo_types.h lays them out); all numbers are big-endian.

use anyhow::{bail, Context};

const SECTOR: usize = 2048;

pub fn be16(b: &[u8], at: usize) -> u16 {
    b.get(at..at + 2).map_or(0, |x| u16::from_be_bytes([x[0], x[1]]))
}

pub fn be32(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).map_or(0, |x| u32::from_be_bytes([x[0], x[1], x[2], x[3]]))
}

/// One entry of VIDEO_TS.IFO's title table: global title `ttn` is title `vts_ttn` of title set `vts`.
#[derive(Debug, Clone, PartialEq)]
pub struct Title {
    pub ttn: u32,
    pub vts: u32,
    pub vts_ttn: u32,
    pub chapters: u32,
    pub angles: u32,
}

/// A cell of a PGC: where it lies in its VOB (sectors from the VOB file's start), still time, cell command.
#[derive(Debug, Clone, PartialEq)]
pub struct Cell {
    pub first_sector: u32,
    pub last_sector: u32,
    /// Seconds of still after the cell; 255 = until a button is pressed.
    pub still: u8,
    /// 1-based index into the PGC's cell commands, 0 = none.
    pub cmd: u8,
    pub seconds: f64,
    pub vob_id: u16,
    pub cell_id: u8,
}

/// A program chain.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Pgc {
    pub seconds: f64,
    pub programs: Vec<u8>,
    pub cells: Vec<Cell>,
    pub pre: Vec<[u8; 8]>,
    pub post: Vec<[u8; 8]>,
    pub cell_cmds: Vec<[u8; 8]>,
    /// 16 colours as (Y, Cr, Cb).
    pub palette: [[u8; 3]; 16],
    pub next: u16,
    pub prev: u16,
    pub goup: u16,
    pub still: u8,
    /// Subpicture stream control words (bit 31: available; bits 28-24: the 4:3 stream number).
    pub subp: [u32; 32],
}

/// The kinds of menu a menu PGC can be the entry of.
pub fn menu_kind(code: u8) -> Option<&'static str> {
    match code {
        2 => Some("title"),
        3 => Some("root"),
        4 => Some("subpicture"),
        5 => Some("audio"),
        6 => Some("angle"),
        7 => Some("chapter"),
        _ => None,
    }
}

/// A menu PGC in a language unit: its number (1-based, as LinkPGCN counts), entry flag and menu kind.
#[derive(Debug, Clone, PartialEq)]
pub struct MenuPgc {
    pub pgcn: u16,
    /// The entry PGC of menu kind `kind` (JumpSS/CallSS and the remote's menu keys land here).
    pub entry: bool,
    /// Menu kind code (2 title, 3 root, 4 subpicture, 5 audio, 6 angle, 7 chapter; 0 none).
    pub kind: u8,
    pub pgc: Pgc,
}

/// A language unit of a menu PGC table.
#[derive(Debug, Clone, PartialEq)]
pub struct LangUnit {
    pub lang: String,
    pub pgcs: Vec<MenuPgc>,
}

/// One IFO: VIDEO_TS.IFO (vts 0) or VTS_NN_0.IFO.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Ifo {
    pub vts: u32,
    /// VMG only: the title table and the number of title sets.
    pub titles: Vec<Title>,
    pub title_sets: u32,
    /// VMG only: the first-play PGC.
    pub first_play: Option<Pgc>,
    pub menus: Vec<LangUnit>,
    /// VTS only: the title PGCs (1-based PGCN = index + 1) and each title's chapters as (pgcn, pgn).
    pub title_pgcs: Vec<Pgc>,
    pub ptts: Vec<Vec<(u16, u16)>>,
    /// Menu video: true = 16:9; PAL (576 lines) or NTSC (480).
    pub menu_wide: bool,
    pub menu_pal: bool,
    /// Menu video picture size (720, 704, 352 wide).
    pub menu_width: u32,
    pub menu_height: u32,
    /// Sector of the menu VOB in the IFO's table (0 = no menu VOB).
    pub menu_vobs: u32,
}

fn bcd(b: u8) -> u32 {
    ((b >> 4) * 10 + (b & 15)) as u32
}

/// A DVD playback time (BCD h:m:s:frames, the top two bits of the frames byte the rate) in seconds.
pub fn dvd_time(b: &[u8], at: usize) -> f64 {
    let Some(t) = b.get(at..at + 4) else { return 0.0 };
    let fps = if t[3] >> 6 == 1 { 25.0 } else { 29.97 };
    let frames = bcd(t[3] & 0x3f) as f64;
    (bcd(t[0]) * 3600 + bcd(t[1]) * 60 + bcd(t[2])) as f64 + frames / fps
}

fn cmds(b: &[u8], at: usize, n: usize) -> Vec<[u8; 8]> {
    (0..n).filter_map(|i| b.get(at + i * 8..at + i * 8 + 8).map(|x| x.try_into().unwrap())).collect()
}

/// A PGC at byte `at` of `b`.
pub fn pgc(b: &[u8], at: usize) -> anyhow::Result<Pgc> {
    if at + 0xEC > b.len() {
        bail!("PGC at {at} runs past the table");
    }
    let p = &b[at..];
    let nprog = p[2] as usize;
    let ncell = p[3] as usize;
    let mut palette = [[0u8; 3]; 16];
    for (i, c) in palette.iter_mut().enumerate() {
        *c = [p[0xA4 + i * 4 + 1], p[0xA4 + i * 4 + 2], p[0xA4 + i * 4 + 3]];
    }
    let mut subp = [0u32; 32];
    for (i, s) in subp.iter_mut().enumerate() {
        *s = be32(p, 0x1C + i * 4);
    }
    let mut out = Pgc {
        seconds: dvd_time(p, 4),
        next: be16(p, 0x9C),
        prev: be16(p, 0x9E),
        goup: be16(p, 0xA0),
        still: p[0xA2],
        palette,
        subp,
        ..Default::default()
    };
    let cmd_off = be16(p, 0xE4) as usize;
    if cmd_off != 0 {
        let (npre, npost, ncellc) = (be16(p, cmd_off) as usize, be16(p, cmd_off + 2) as usize, be16(p, cmd_off + 4) as usize);
        let c0 = cmd_off + 8;
        out.pre = cmds(p, c0, npre);
        out.post = cmds(p, c0 + npre * 8, npost);
        out.cell_cmds = cmds(p, c0 + (npre + npost) * 8, ncellc);
    }
    let prog_off = be16(p, 0xE6) as usize;
    if prog_off != 0 {
        out.programs = p.get(prog_off..prog_off + nprog).unwrap_or(&[]).to_vec();
    }
    let cell_off = be16(p, 0xE8) as usize;
    let pos_off = be16(p, 0xEA) as usize;
    if cell_off != 0 {
        for i in 0..ncell {
            let c = cell_off + i * 24;
            if c + 24 > p.len() {
                break;
            }
            let (vob_id, cell_id) = if pos_off != 0 { (be16(p, pos_off + i * 4), p.get(pos_off + i * 4 + 3).copied().unwrap_or(0)) } else { (0, 0) };
            out.cells.push(Cell {
                still: p[c + 2],
                cmd: p[c + 3],
                seconds: dvd_time(p, c + 4),
                first_sector: be32(p, c + 8),
                last_sector: be32(p, c + 20),
                vob_id,
                cell_id,
            });
        }
    }
    Ok(out)
}

/// A PGCI unit table (menu PGCs by language unit) at byte `at`.
fn pgci_ut(b: &[u8], at: usize) -> anyhow::Result<Vec<LangUnit>> {
    let nlu = be16(b, at) as usize;
    let mut out = Vec::new();
    for i in 0..nlu.min(100) {
        let sp = at + 8 + i * 8;
        let code = b.get(sp..sp + 2).unwrap_or(b"??");
        let lang: String = code.iter().map(|&c| if c.is_ascii_graphic() { c as char } else { '?' }).collect();
        let lu = at + be32(b, sp + 4) as usize;
        let npgc = be16(b, lu) as usize;
        let mut pgcs = Vec::new();
        for j in 0..npgc.min(999) {
            let ps = lu + 8 + j * 8;
            let cat = b.get(ps).copied().unwrap_or(0);
            let start = lu + be32(b, ps + 4) as usize;
            let pgc = pgc(b, start).with_context(|| format!("menu PGC {} of language unit {lang}", j + 1))?;
            pgcs.push(MenuPgc { pgcn: j as u16 + 1, entry: cat & 0x80 != 0, kind: cat & 0x0f, pgc });
        }
        out.push(LangUnit { lang, pgcs });
    }
    Ok(out)
}

fn video_attr(ifo: &mut Ifo, b: &[u8]) {
    let (a0, a1) = (b.get(0x100).copied().unwrap_or(0), b.get(0x101).copied().unwrap_or(0));
    ifo.menu_pal = (a0 >> 4) & 3 == 1;
    ifo.menu_wide = (a0 >> 2) & 3 == 3;
    ifo.menu_height = if ifo.menu_pal { 576 } else { 480 };
    ifo.menu_width = match (a1 >> 3) & 7 {
        1 => 704,
        2 => 352,
        3 => {
            ifo.menu_height /= 2;
            352
        }
        _ => 720,
    };
}

/// Parse VIDEO_TS.IFO (`vts` 0) or VTS_NN_0.IFO.
pub fn parse(b: &[u8], vts: u32) -> anyhow::Result<Ifo> {
    let mut ifo = Ifo { vts, ..Default::default() };
    let magic = b.get(..12).unwrap_or(b"");
    video_attr(&mut ifo, b);
    if vts == 0 {
        if magic != b"DVDVIDEO-VMG" {
            bail!("VIDEO_TS.IFO: not a video manager");
        }
        ifo.title_sets = be16(b, 0x3E) as u32;
        let fp = be32(b, 0x84) as usize;
        if fp != 0 {
            ifo.first_play = pgc(b, fp).ok();
        }
        ifo.menu_vobs = be32(b, 0xC0);
        let tt = be32(b, 0xC4) as usize * SECTOR;
        if tt != 0 {
            let n = be16(b, tt) as usize;
            for i in 0..n.min(99) {
                let e = tt + 8 + i * 12;
                if e + 12 > b.len() {
                    break;
                }
                ifo.titles.push(Title {
                    ttn: i as u32 + 1,
                    angles: b[e + 1] as u32,
                    chapters: be16(b, e + 2) as u32,
                    vts: b[e + 6] as u32,
                    vts_ttn: b[e + 7] as u32,
                });
            }
        }
        let ut = be32(b, 0xC8) as usize * SECTOR;
        if ut != 0 {
            ifo.menus = pgci_ut(b, ut)?;
        }
    } else {
        if magic != b"DVDVIDEO-VTS" {
            bail!("VTS_{vts:02}_0.IFO: not a title set");
        }
        ifo.menu_vobs = be32(b, 0xC0);
        let ptt = be32(b, 0xC8) as usize * SECTOR;
        let pgcit = be32(b, 0xCC) as usize * SECTOR;
        let ut = be32(b, 0xD0) as usize * SECTOR;
        if pgcit != 0 {
            let n = be16(b, pgcit) as usize;
            for i in 0..n.min(999) {
                let start = pgcit + be32(b, pgcit + 8 + i * 8 + 4) as usize;
                ifo.title_pgcs.push(pgc(b, start).unwrap_or_default());
            }
        }
        if ptt != 0 {
            let n = be16(b, ptt) as usize;
            let end = be32(b, ptt + 4) as usize + 1;
            let offs: Vec<usize> = (0..n.min(99)).map(|i| be32(b, ptt + 8 + i * 4) as usize).collect();
            for (i, &o) in offs.iter().enumerate() {
                let stop = offs.get(i + 1).copied().unwrap_or(end);
                let mut v = Vec::new();
                let mut at = o;
                while at + 4 <= stop && ptt + at + 4 <= b.len() {
                    v.push((be16(b, ptt + at), be16(b, ptt + at + 2)));
                    at += 4;
                }
                ifo.ptts.push(v);
            }
        }
        if ut != 0 {
            ifo.menus = pgci_ut(b, ut)?;
        }
    }
    Ok(ifo)
}
