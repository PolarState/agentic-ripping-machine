//! A DVD title read by its cells, outside DVD navigation: the rip's last resort for a title MakeMKV skips and
//! ffmpeg's dvdvideo demuxer (libdvdnav) cannot play from the image. (owner: capture worker)
//!
//! The title's cells are found from the IFOs alone: VIDEO_TS.IFO's title table gives the title set, the title
//! set's IFO (located through UDF) says where its title VOBs start (VTSTT_VOBS, counted from the IFO's own first
//! sector, so a UDF entry that lies about a VOB file's size or place does not matter) and lists the cells by
//! sector. libdvdcss (loaded at run time) cracks the title key at the start of the title VOBs and descrambles
//! the cells; they are written into a scratch VIDEO_TS folder: the two IFOs (and their BUPs) and the title VOBs,
//! decrypted, with only the title's cells filled in (the rest left as holes). VIDEO_TS.IFO's first-play program
//! is replaced by a jump to the title, so libdvdnav does not wander into a copy-protected disc's decoy title sets
//! (THOMAS_CROWN_AFFAIR_PANSCAN's first play jumps to title 4, whose IFO is MPEG data). ffmpeg's dvdvideo
//! demuxer then rips the folder like a disc: streams, languages, subtitle palettes, chapters and timestamps the
//! same as from an image.
//!
//! Every NAV pack read must carry its own address (nv_pck_lbn, counted from the title VOBs' start). One that does
//! not means the image holds data from elsewhere at that place: both DVDs captured on the WH16NS60 drive in
//! December 2026 (MI2, THOMAS_CROWN_AFFAIR_PANSCAN) have, from disc sector about 2,075,300 on, ECC blocks whose
//! last 12 sectors are the sectors 1234 earlier and whose first 4 come from later. Such stretches are reported
//! (`misplaced`), with the title's playing time they cover, so the rip can say which sectors to read again.
//!
//! libdvdcss takes its key cache from DVDCSS_CACHE when the image is opened, so the reading runs in a child
//! process (`disc-ripper dvd-cells ISO TITLE DIR`) with the capture's scratch key cache in its environment.

use std::ffi::{CString, c_char, c_int, c_void};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use serde_json::{Value, json};

use crate::menus::ifo;
use crate::util;

const SECTOR: usize = 2048;
/// Sectors per VOB file written (1 GiB, as on discs).
const VOB_FILE_SECTORS: u64 = 512 * 1024;
/// Sectors read and descrambled at once.
const CHUNK: usize = 512;
/// Misplaced NAV packs closer than this many sectors are one damaged stretch.
const DAMAGE_GAP: u32 = 4096;
const DVDCSS_SEEK_KEY: c_int = 2;
const DVDCSS_READ_DECRYPT: c_int = 1;

/// The libdvdcss entry points.
struct Css {
    _lib: libloading::Library,
    open: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    close: unsafe extern "C" fn(*mut c_void) -> c_int,
    seek: unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int,
    read: unsafe extern "C" fn(*mut c_void, *mut c_void, c_int, c_int) -> c_int,
}

/// An image opened through libdvdcss, closed on drop.
struct CssImage {
    css: Css,
    h: *mut c_void,
}

impl CssImage {
    fn open(iso: &Path) -> anyhow::Result<CssImage> {
        // SAFETY: loading the system's libdvdcss; each symbol gets the signature declared in dvdcss.h.
        let css = unsafe {
            let l = ["libdvdcss.so.2", "libdvdcss.so"]
                .iter()
                .find_map(|n| libloading::Library::new(*n).ok())
                .ok_or_else(|| anyhow!("cannot load libdvdcss (libdvdcss.so.2)"))?;
            macro_rules! sym {
                ($name:literal) => {
                    *l.get(concat!($name, "\0").as_bytes()).with_context(|| format!("libdvdcss: no {}", $name))?
                };
            }
            Css { open: sym!("dvdcss_open"), close: sym!("dvdcss_close"), seek: sym!("dvdcss_seek"), read: sym!("dvdcss_read"), _lib: l }
        };
        let p = CString::new(iso.to_string_lossy().as_bytes()).map_err(|_| anyhow!("path with a NUL byte"))?;
        // SAFETY: dvdcss_open takes a C path and returns a handle or NULL.
        let h = unsafe { (css.open)(p.as_ptr()) };
        if h.is_null() {
            bail!("libdvdcss cannot open {}", iso.display());
        }
        Ok(CssImage { css, h })
    }

    /// Find the title key of the VOBs starting at `sector` (cracked from the image, or from the key cache).
    fn key(&mut self, sector: u32) -> anyhow::Result<()> {
        // SAFETY: an open handle.
        if unsafe { (self.css.seek)(self.h, sector as c_int, DVDCSS_SEEK_KEY) } < 0 {
            bail!("libdvdcss found no title key for the VOBs at sector {sector}");
        }
        Ok(())
    }

    /// Up to `buf.len() / 2048` sectors from `sector`, descrambled; the number read.
    fn read(&mut self, sector: u32, buf: &mut [u8]) -> anyhow::Result<usize> {
        let n = buf.len() / SECTOR;
        // SAFETY: an open handle; buf has room for n sectors.
        let got = unsafe {
            if (self.css.seek)(self.h, sector as c_int, 0) < 0 {
                bail!("libdvdcss cannot seek to sector {sector}");
            }
            (self.css.read)(self.h, buf.as_mut_ptr().cast(), n as c_int, DVDCSS_READ_DECRYPT)
        };
        if got <= 0 {
            bail!("libdvdcss cannot read or descramble sector {sector} (no title key?)");
        }
        Ok(got as usize)
    }
}

impl Drop for CssImage {
    fn drop(&mut self) {
        // SAFETY: the handle from dvdcss_open, closed once.
        unsafe { (self.css.close)(self.h) };
    }
}

/// Where a title set's title VOBs lie, from its IFO: (first sector counted from the IFO's first sector, sectors).
/// The IFO's header gives the title set's last sector, the IFO's last sector and VTSTT_VOBS; the BUP (as long
/// as the IFO) closes the set.
pub fn title_vobs(vts_ifo: &[u8]) -> Option<(u32, u32)> {
    if vts_ifo.get(..12)? != b"DVDVIDEO-VTS" {
        return None;
    }
    let (last, last_ifo, vobs) = (ifo::be32(vts_ifo, 0x0C), ifo::be32(vts_ifo, 0x1C), ifo::be32(vts_ifo, 0xC4));
    let n = last.checked_sub(last_ifo)?.checked_sub(vobs)?;
    (vobs > last_ifo && n > 0).then_some((vobs, n))
}

/// One cell of a title: its sectors (counted from the title VOBs' start) and playing time.
#[derive(Debug, Clone, PartialEq)]
pub struct TitleCell {
    pub first: u32,
    pub last: u32,
    pub seconds: f64,
}

/// The cells title `vts_ttn` of a title set plays, in order: those of each PGC its chapters name, from the cell
/// of the first program the title enters it at.
pub fn title_cells(vts: &ifo::Ifo, vts_ttn: u32) -> Vec<TitleCell> {
    let Some(ptt) = vts.ptts.get(vts_ttn.saturating_sub(1) as usize) else { return Vec::new() };
    let mut out = Vec::new();
    let mut seen: Vec<u16> = Vec::new();
    for &(pgcn, pgn) in ptt {
        if seen.contains(&pgcn) {
            continue;
        }
        seen.push(pgcn);
        let Some(pgc) = vts.title_pgcs.get(pgcn.saturating_sub(1) as usize) else { continue };
        let from = pgc.programs.get(pgn.saturating_sub(1) as usize).map_or(1, |&c| c.max(1)) as usize;
        out.extend(pgc.cells.iter().skip(from - 1).map(|c| TitleCell { first: c.first_sector, last: c.last_sector, seconds: c.seconds }));
    }
    out
}

/// Make VIDEO_TS.IFO's first-play program jump straight to title `ttn` (JumpTT): its pre-, post- and cell
/// commands become no-ops but the first, which is the jump. False when there is no first-play program with a
/// command table to rewrite (libdvdnav then starts at the first menu, as the disc would).
pub fn patch_first_play(vmg: &mut [u8], ttn: u8) -> bool {
    if vmg.get(..12) != Some(b"DVDVIDEO-VMG".as_slice()) {
        return false;
    }
    let fp = ifo::be32(vmg, 0x84) as usize;
    if fp == 0 || fp + 0xEC > vmg.len() {
        return false;
    }
    let co = ifo::be16(vmg, fp + 0xE4) as usize;
    let at = fp + co;
    if co == 0 || at + 8 > vmg.len() {
        return false;
    }
    let n: usize = (0..3).map(|i| ifo::be16(vmg, at + 2 * i) as usize).sum();
    if n == 0 || at + 8 + n * 8 > vmg.len() {
        return false;
    }
    vmg[at + 8..at + 8 + n * 8].fill(0);
    vmg[at + 8..at + 16].copy_from_slice(&[0x30, 0x02, 0, 0, 0, ttn, 0, 0]);
    true
}

/// The own address (nv_pck_lbn) of a sector that is a NAV pack: pack header, then a private stream 2 packet
/// holding the PCI (substream 0).
pub fn nav_lbn(s: &[u8]) -> Option<u32> {
    (s.len() >= SECTOR && s[14..18] == [0, 0, 1, 0xBB] && s[0x26..0x2A] == [0, 0, 1, 0xBF] && s[0x2C] == 0).then(|| ifo::be32(s, 0x2D))
}

/// A stretch of the title VOBs where NAV packs carry another place's address.
#[derive(Debug, Clone, PartialEq)]
pub struct Misplaced {
    pub first: u32,
    pub last: u32,
    pub nav_packs: u32,
}

/// Record a NAV pack at `sector` with address `lbn` (counted alike).
pub fn note_nav(damage: &mut Vec<Misplaced>, sector: u32, lbn: u32) {
    if lbn == sector {
        return;
    }
    match damage.last_mut() {
        Some(d) if sector <= d.last + DAMAGE_GAP => {
            d.last = sector;
            d.nav_packs += 1;
        }
        _ => damage.push(Misplaced { first: sector, last: sector, nav_packs: 1 }),
    }
}

/// The title's playing time at `sector` (cells in play order; within a cell, in proportion to its sectors).
pub fn time_at(cells: &[TitleCell], sector: u32) -> Option<f64> {
    let mut t = 0.0;
    for c in cells {
        if (c.first..=c.last).contains(&sector) {
            return Some(t + c.seconds * (sector - c.first) as f64 / (c.last - c.first + 1) as f64);
        }
        t += c.seconds;
    }
    None
}

/// The VOB file and byte offset of title VOB sector `s` in the folder written.
fn vob_place(s: u64) -> (u64, u64) {
    (s / VOB_FILE_SECTORS + 1, (s % VOB_FILE_SECTORS) * SECTOR as u64)
}

/// Read title `ttn` of `iso` by its cells into the VIDEO_TS folder `dir` (see the module comment); the report.
pub fn extract(iso: &Path, ttn: u32, dir: &Path) -> anyhow::Result<Value> {
    let udf = crate::udf::Image::open(iso)?;
    let mut vmg = udf.read("/VIDEO_TS/VIDEO_TS.IFO", 1 << 20)?;
    let vmgi = ifo::parse(&vmg, 0)?;
    let t = vmgi.titles.iter().find(|t| t.ttn == ttn).ok_or_else(|| anyhow!("VIDEO_TS.IFO lists no title {ttn}"))?.clone();
    let name = format!("VTS_{:02}_0", t.vts);
    let ifo_lba = udf.lba(&format!("/VIDEO_TS/{name}.IFO"), 0)?;
    drop(udf);
    let mut img = File::open(iso).with_context(|| iso.display().to_string())?;
    let image_sectors = img.metadata()?.len() / SECTOR as u64;
    let mut head = vec![0u8; SECTOR];
    img.seek(SeekFrom::Start(ifo_lba as u64 * SECTOR as u64))?;
    img.read_exact(&mut head)?;
    if &head[..12] != b"DVDVIDEO-VTS" {
        bail!("{name}.IFO (sector {ifo_lba}) is not a title set IFO");
    }
    let ifo_sectors = ifo::be32(&head, 0x1C) as usize + 1;
    let mut vts = vec![0u8; ifo_sectors * SECTOR];
    img.seek(SeekFrom::Start(ifo_lba as u64 * SECTOR as u64))?;
    img.read_exact(&mut vts).with_context(|| format!("{name}.IFO: {ifo_sectors} sectors"))?;
    let (vobs, n) = title_vobs(&vts).ok_or_else(|| anyhow!("{name}.IFO gives no title VOBs"))?;
    let base = ifo_lba + vobs;
    if base as u64 + n as u64 > image_sectors {
        bail!("{name}'s title VOBs (sectors {base}..{}) run past the image ({image_sectors} sectors)", base as u64 + n as u64);
    }
    let vtsi = ifo::parse(&vts, t.vts)?;
    let cells = title_cells(&vtsi, t.vts_ttn);
    if cells.is_empty() {
        bail!("{name}.IFO has no cells for its title {}", t.vts_ttn);
    }
    if let Some(c) = cells.iter().find(|c| c.last < c.first || c.last >= n) {
        bail!("{name}: a cell (sectors {}..{}) lies outside the title VOBs ({n} sectors)", c.first, c.last);
    }

    let vd = dir.join("VIDEO_TS");
    fs::create_dir_all(&vd)?;
    let patched = patch_first_play(&mut vmg, ttn as u8);
    for ext in ["IFO", "BUP"] {
        fs::write(vd.join(format!("VIDEO_TS.{ext}")), &vmg)?;
        fs::write(vd.join(format!("{name}.{ext}")), &vts)?;
    }
    let files = (n as u64).div_ceil(VOB_FILE_SECTORS);
    let mut vob: Vec<File> = (1..=files)
        .map(|k| File::create(vd.join(format!("VTS_{:02}_{k}.VOB", t.vts))))
        .collect::<Result<_, _>>()?;
    for (k, f) in vob.iter().enumerate() {
        let start = k as u64 * VOB_FILE_SECTORS;
        f.set_len((n as u64 - start).min(VOB_FILE_SECTORS) * SECTOR as u64)?;
    }

    let mut css = CssImage::open(iso)?;
    css.key(base)?;
    let mut buf = vec![0u8; CHUNK * SECTOR];
    let (mut written, mut scrambled, mut navs) = (0u64, 0u64, 0u64);
    let mut damage = Vec::new();
    let mut ranges: Vec<(u32, u32)> = cells.iter().map(|c| (c.first, c.last)).collect();
    ranges.sort();
    ranges.dedup();
    let mut done_to = 0u32; // cells can repeat or overlap: each sector once
    for (first, last) in ranges {
        let mut s = first.max(done_to);
        while s <= last {
            let want = ((last - s + 1) as usize).min(CHUNK);
            let got = css.read(base + s, &mut buf[..want * SECTOR])?;
            for i in 0..got {
                let sec = &buf[i * SECTOR..(i + 1) * SECTOR];
                if sec[0x14] & 0x30 != 0 {
                    scrambled += 1;
                }
                if let Some(lbn) = nav_lbn(sec) {
                    navs += 1;
                    note_nav(&mut damage, s + i as u32, lbn);
                }
            }
            // A read stays inside one VOB file unless it crosses a 1 GiB boundary: write it in pieces.
            let mut i = 0usize;
            while i < got {
                let (k, off) = vob_place(s as u64 + i as u64);
                let room = (VOB_FILE_SECTORS - (s as u64 + i as u64) % VOB_FILE_SECTORS) as usize;
                let m = room.min(got - i);
                let f = &mut vob[k as usize - 1];
                f.seek(SeekFrom::Start(off))?;
                f.write_all(&buf[i * SECTOR..(i + m) * SECTOR])?;
                i += m;
            }
            written += got as u64;
            s += got as u32;
        }
        done_to = done_to.max(last + 1);
    }
    for f in &mut vob {
        f.flush()?;
    }
    if scrambled > 0 {
        bail!("libdvdcss left {scrambled} of {written} sectors of title {ttn} scrambled (wrong title key?)");
    }
    let misplaced: Vec<Value> = damage
        .iter()
        .map(|d| {
            let at = |s: u32| time_at(&cells, s).map(|x| crate::media::round(x, 1));
            json!({"first_sector": d.first, "last_sector": d.last, "disc_first": base + d.first, "disc_last": base + d.last,
                   "from_s": at(d.first), "to_s": at(d.last), "nav_packs": d.nav_packs})
        })
        .collect();
    Ok(json!({"title": ttn, "vts": t.vts, "vts_ttn": t.vts_ttn, "cells": cells.len(), "title_vobs_sector": base,
              "title_vobs_sectors": n, "sectors": written, "nav_packs": navs, "first_play_patched": patched,
              "seconds": crate::media::round(cells.iter().map(|c| c.seconds).sum(), 1), "misplaced": misplaced}))
}

/// Read title `ttn` of `iso` into `dir` in a child process with `env` (the capture's CSS key cache); its report.
pub fn extract_in_child(iso: &Path, ttn: u32, dir: &Path, env: &[(String, String)]) -> anyhow::Result<Value> {
    let exe = std::env::current_exe().context("cannot find my own executable")?;
    let mut c = Command::new(exe);
    c.arg("dvd-cells").arg(iso).arg(ttn.to_string()).arg(dir);
    for (k, v) in env {
        c.env(k, v);
    }
    let o = util::run(&mut c, Some(Duration::from_secs(3600)))?;
    if !o.status.success() {
        let err = util::lossy(&o.stderr);
        let last = err.lines().rev().find(|l| !l.trim().is_empty() && !l.starts_with("libdvdcss")).unwrap_or("").trim().to_string();
        bail!("reading DVD title {ttn} by its cells failed (exit {}): {last}", o.status.code().unwrap_or(-1));
    }
    serde_json::from_slice(&o.stdout).context("the cell reader's report")
}

/// `dvd-cells ISO TITLE DIR`: the child's side; the report on stdout.
pub fn cli(args: &[String]) -> anyhow::Result<()> {
    let [iso, ttn, dir] = args else { bail!("usage: dvd-cells ISO TITLE DIR") };
    let ttn: u32 = ttn.parse().context("TITLE")?;
    let r = extract(Path::new(iso), ttn, Path::new(dir))?;
    println!("{r}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TC_VMG: &[u8] = include_bytes!("../tests/fixtures/dvdcells/thomas_crown_VIDEO_TS.IFO");
    const TC_VTS: &[u8] = include_bytes!("../tests/fixtures/dvdcells/thomas_crown_VTS_01_0.IFO");
    const MI2_VMG: &[u8] = include_bytes!("../tests/fixtures/dvdcells/mi2_VIDEO_TS.IFO");
    const MI2_VTS: &[u8] = include_bytes!("../tests/fixtures/dvdcells/mi2_VTS_06_0.IFO");

    /// The two discs MakeMKV and libdvdnav both fail on: where their main titles' VOBs and cells are.
    #[test]
    fn title_vobs_and_cells() {
        let vmg = ifo::parse(TC_VMG, 0).unwrap();
        let t1 = &vmg.titles[0];
        assert_eq!((t1.vts, t1.vts_ttn), (1, 1));
        // VTS_01_0.IFO at sector 392 (UDF); its title VOBs at 392 + 39884 = 40276, where UDF has VTS_01_1.VOB.
        assert_eq!(title_vobs(TC_VTS), Some((39884, 2174618)));
        let cells = title_cells(&ifo::parse(TC_VTS, 1).unwrap(), 1);
        assert_eq!(cells.len(), 38);
        assert_eq!(cells.last().unwrap().last, 2174617, "the last cell ends at the title VOBs' last sector");
        let total: f64 = cells.iter().map(|c| c.seconds).sum();
        assert!((total - 6801.8).abs() < 1.0, "{total}");
        // ffmpeg over the cell reader's folder stopped at 1:45:43, in cell 36, where the misplaced data starts.
        let at = time_at(&cells, 2035162).unwrap();
        assert!((at - 6346.0).abs() < 5.0, "{at}");

        let vmg = ifo::parse(MI2_VMG, 0).unwrap();
        let t1 = &vmg.titles[0];
        assert_eq!((t1.vts, t1.vts_ttn), (6, 1));
        assert_eq!(title_vobs(MI2_VTS).map(|v| v.0), Some(211222), "563962 + 211222 = 775184, VTS_06_1.VOB");
        let cells = title_cells(&ifo::parse(MI2_VTS, 6).unwrap(), 1);
        assert_eq!(cells.len(), 36);
        assert_eq!((cells[18].first, cells[18].last), (1276704, 1303912), "cell 19");
        let total: f64 = cells.iter().map(|c| c.seconds).sum();
        assert!((total - 7405.0).abs() < 1.0, "{total}");
        assert!(title_vobs(TC_VMG).is_none(), "a VMG has no title VOBs");
    }

    /// Thomas Crown's first play sets registers and jumps to title 4 (VTS 3, a decoy whose IFO is MPEG data);
    /// patched, it jumps to the title being read and does nothing else.
    #[test]
    fn first_play_jumps_to_the_title() {
        let mut v = TC_VMG.to_vec();
        let fp = ifo::be32(&v, 0x84) as usize;
        let before = ifo::parse(&v, 0).unwrap().first_play.unwrap();
        assert_eq!(before.post, vec![[0x30, 0x02, 0, 0, 0, 4, 0, 0]], "JumpTT 4");
        assert!(patch_first_play(&mut v, 1));
        let after = ifo::parse(&v, 0).unwrap().first_play.unwrap();
        assert_eq!(after.pre, vec![[0x30, 0x02, 0, 0, 0, 1, 0, 0], [0; 8]]);
        assert_eq!(after.post, vec![[0u8; 8]]);
        assert_eq!(v.len(), TC_VMG.len());
        assert_eq!(v[..fp], TC_VMG[..fp], "nothing before the first-play PGC changes");
        assert_eq!(ifo::parse(&v, 0).unwrap().titles, ifo::parse(TC_VMG, 0).unwrap().titles);
        assert!(!patch_first_play(&mut TC_VTS.to_vec(), 1), "not a VMG");
    }

    fn nav_sector(lbn: u32) -> Vec<u8> {
        let mut s = vec![0u8; SECTOR];
        s[..4].copy_from_slice(&[0, 0, 1, 0xBA]);
        s[14..18].copy_from_slice(&[0, 0, 1, 0xBB]);
        s[0x26..0x2A].copy_from_slice(&[0, 0, 1, 0xBF]);
        s[0x2D..0x31].copy_from_slice(&lbn.to_be_bytes());
        s
    }

    /// MI2's damage: NAV packs whose address is 1234 sectors back or 14 ahead of where they lie, alternating,
    /// make one stretch; a NAV pack where it belongs is not damage, and stretches far apart stay apart.
    #[test]
    fn misplaced_nav_packs() {
        assert_eq!(nav_lbn(&nav_sector(1300141)), Some(1300141));
        let mut video = nav_sector(5);
        video[0x26..0x2A].copy_from_slice(&[0, 0, 1, 0xE0]);
        assert_eq!(nav_lbn(&video), None);
        let mut d = Vec::new();
        for (s, lbn) in [(1300141, 1300141), (1300397, 1299163), (1302115, 1302129), (1302139, 1300905), (1332344, 1331110)] {
            note_nav(&mut d, s, lbn);
        }
        note_nav(&mut d, 1332516, 1332516);
        assert_eq!(d.len(), 2, "{d:?}");
        assert_eq!(d[0], Misplaced { first: 1300397, last: 1302139, nav_packs: 3 });
        assert_eq!(d[1].first, 1332344);
    }

    #[test]
    fn vob_files() {
        assert_eq!(vob_place(0), (1, 0));
        assert_eq!(vob_place(VOB_FILE_SECTORS - 1), (1, (VOB_FILE_SECTORS - 1) * 2048));
        assert_eq!(vob_place(VOB_FILE_SECTORS), (2, 0));
    }
}
