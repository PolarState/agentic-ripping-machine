//! Whether a DVD image holds the right sectors: every NAV pack's own address against where it lies. (owner: capture worker)
//!
//! A drive can return other sectors' data without an error: the WH16NS60 did on all three DVDs imaged on it in
//! December 2026 (MI2, THOMAS_CROWN_AFFAIR_PANSCAN, PAYBACK), from disc sector 2,075,362 on, while ddrescue counted
//! every sector as read. A DVD's VOBs carry a NAV pack at the start of each VOBU (0.4-1 s of video, about 170
//! sectors) with its address counted from the start of its VOB set (nv_pck_lbn); packs are not scrambled, so
//! this needs no keys and reads the image once.
//!
//! The VOB sets' starts come from the UDF filesystem (VIDEO_TS.VOB, VTS_nn_0.VOB, VTS_nn_1.VOB) and from the NAV
//! packs with address 0. A NAV pack is in place when its sector minus its address is one of those starts. Around
//! NAV packs that are not, everything from the last one in place to the next one in place is suspect: that is as
//! close as NAV packs say where the damage begins and ends. Damage that falls between two NAV packs, or in files
//! without any (IFO, BUP), is not seen.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, bail};
use serde::Serialize;

use crate::{dvdcells, udf};

const SECTOR: usize = 2048;
/// Sectors read at once.
const CHUNK: usize = 4096;
/// Misplaced NAV packs closer than this many sectors are one stretch, whatever lies between them.
const GAP: u64 = 4096;

/// A NAV pack: the image sector it lies at and its own address.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Nav {
    pub sector: u64,
    pub lbn: u64,
}

impl Nav {
    /// Where the VOB set would start for this NAV pack to be in place.
    fn base(&self) -> Option<u64> {
        self.sector.checked_sub(self.lbn)
    }
}

/// Image sectors `first_sector..=last_sector` that may hold other sectors' data.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Stretch {
    pub first_sector: u64,
    pub last_sector: u64,
    /// Misplaced NAV packs in it.
    pub nav_packs: usize,
}

impl Stretch {
    pub fn sectors(&self) -> u64 {
        self.last_sector - self.first_sector + 1
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub sectors: u64,
    pub nav_packs: usize,
    /// VOB sets found (starts with NAV packs in place).
    pub vob_sets: usize,
    pub misplaced_nav_packs: usize,
    pub misplaced_sectors: u64,
    pub misplaced: Vec<Stretch>,
}

/// The stretches of an image of `sectors` sectors around misplaced NAV packs. `navs` in sector order; `listed`:
/// the VOB sets' starts from the filesystem (may be empty). Also the starts with NAV packs in place.
pub fn stretches(navs: &[Nav], listed: &BTreeSet<u64>, sectors: u64) -> (Vec<Stretch>, usize) {
    let mut starts = listed.clone();
    starts.extend(navs.iter().filter(|n| n.lbn == 0).map(|n| n.sector));
    let in_place = |n: &Nav, starts: &BTreeSet<u64>| n.base().is_some_and(|b| starts.contains(&b));
    // Misplaced data can hold a VOB set's first NAV pack too, which looks like a start. One the filesystem does not
    // list is dropped, until none is, when a misplaced NAV pack lies shortly before it, or a NAV pack of an earlier
    // VOB set after it (the sets follow each other, so its set would have ended).
    loop {
        let bad: BTreeSet<u64> = navs.iter().filter(|n| !in_place(n, &starts)).map(|n| n.sector).collect();
        let mut ends: BTreeMap<u64, u64> = BTreeMap::new(); // start -> its last NAV pack
        for n in navs.iter().filter(|n| in_place(n, &starts)) {
            ends.insert(n.sector - n.lbn, n.sector);
        }
        let doubtful: Vec<u64> = starts
            .iter()
            .copied()
            .filter(|s| !listed.contains(s))
            .filter(|s| bad.range(s.saturating_sub(GAP)..*s).next().is_some() || ends.range(..*s).any(|(_, end)| end > s))
            .collect();
        if doubtful.is_empty() {
            break;
        }
        for s in doubtful {
            starts.remove(&s);
        }
    }
    let mut out: Vec<Stretch> = Vec::new();
    let mut last_good: Option<u64> = None;
    let mut last_bad: Option<u64> = None;
    let mut open = false; // the last stretch waits for the next NAV pack in place
    let mut sets = BTreeSet::new();
    for n in navs {
        if in_place(n, &starts) {
            if open {
                out.last_mut().unwrap().last_sector = n.sector - 1;
                open = false;
            }
            last_good = Some(n.sector);
            sets.extend(n.base());
            continue;
        }
        match out.last_mut() {
            Some(s) if open || last_bad.is_some_and(|b| n.sector - b <= GAP) => s.nav_packs += 1,
            _ => out.push(Stretch { first_sector: last_good.map_or(0, |g| g + 1), last_sector: n.sector, nav_packs: 1 }),
        }
        open = true;
        last_bad = Some(n.sector);
    }
    if open {
        out.last_mut().unwrap().last_sector = sectors.saturating_sub(1);
    }
    (out, sets.len())
}

/// Whether `path` is the first file of a VOB set: the menus' VOBs, or a title set's first title VOB.
fn starts_vob_set(path: &str) -> bool {
    let Some(name) = path.to_ascii_uppercase().strip_prefix("/VIDEO_TS/").map(String::from) else { return false };
    name == "VIDEO_TS.VOB" || (name.starts_with("VTS_") && (name.ends_with("_0.VOB") || name.ends_with("_1.VOB")))
}

/// The VOB sets' first sectors from the image's UDF filesystem.
fn listed_starts(iso: &Path) -> anyhow::Result<BTreeSet<u64>> {
    let img = udf::Image::open(iso)?;
    let mut out = BTreeSet::new();
    for (p, size) in img.walk()? {
        if size > 0 && starts_vob_set(&p) {
            out.insert(img.lba(&p, 0)? as u64);
        }
    }
    out.remove(&0); // no sector known
    Ok(out)
}

/// Every NAV pack of the image, and the image's size in sectors.
fn scan(iso: &Path) -> anyhow::Result<(Vec<Nav>, u64)> {
    let mut f = File::open(iso).with_context(|| iso.display().to_string())?;
    let mut buf = vec![0u8; CHUNK * SECTOR];
    let (mut navs, mut at) = (Vec::new(), 0u64);
    loop {
        let mut got = 0;
        while got < buf.len() {
            match f.read(&mut buf[got..])? {
                0 => break,
                n => got += n,
            }
        }
        for (i, s) in buf[..got].chunks_exact(SECTOR).enumerate() {
            if let Some(lbn) = dvdcells::nav_lbn(s) {
                navs.push(Nav { sector: at + i as u64, lbn: lbn as u64 });
            }
        }
        at += (got / SECTOR) as u64;
        if got < buf.len() {
            return Ok((navs, at));
        }
    }
}

/// Check a DVD image (read only).
pub fn check(iso: &Path) -> anyhow::Result<Report> {
    let (navs, sectors) = scan(iso)?;
    // without a readable filesystem (a partial image) the NAV packs with address 0 alone give the starts
    let listed = listed_starts(iso).unwrap_or_default();
    let (misplaced, vob_sets) = stretches(&navs, &listed, sectors);
    Ok(Report {
        sectors,
        nav_packs: navs.len(),
        vob_sets,
        misplaced_nav_packs: misplaced.iter().map(|s| s.nav_packs).sum(),
        misplaced_sectors: misplaced.iter().map(Stretch::sectors).sum(),
        misplaced,
    })
}

/// `nav-check IMAGE`: the report on stdout; an error when any NAV pack is misplaced. Writes nothing else.
pub fn cli(args: &[String]) -> anyhow::Result<()> {
    let [iso] = args else { bail!("usage: nav-check IMAGE (disc.iso, or a capture folder)") };
    let p = Path::new(iso);
    let r = check(&if p.is_dir() { p.join("disc.iso") } else { p.to_path_buf() })?;
    println!("{}", serde_json::to_string_pretty(&r)?);
    if !r.misplaced.is_empty() {
        bail!("{} NAV packs carry other sectors' addresses ({} sectors are suspect)", r.misplaced_nav_packs, r.misplaced_sectors);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// NAV packs (sector, own address) of the PAYBACK image made on the WH16NS60 (2026-12-22), and the VOB sets'
    /// starts its filesystem lists. Compared with a clean image of the disc, sectors 2,075,362-2,198,463 differ.
    fn payback() -> (Vec<Nav>, BTreeSet<u64>) {
        let navs = include_str!("../tests/fixtures/payback_damaged.nav")
            .lines()
            .map(|l| l.split_once(' ').unwrap())
            .map(|(s, l)| Nav { sector: s.parse().unwrap(), lbn: l.parse().unwrap() })
            .collect();
        (navs, [301, 579, 692, 742, 2127, 2061852, 2061965, 2103400, 2103513, 2169942, 2170055].into())
    }
    const DAMAGE: (u64, u64) = (2_075_362, 2_198_463);

    #[test]
    fn payback_damage() {
        let (navs, listed) = payback();
        let (s, _) = stretches(&navs, &listed, 2_278_470);
        assert_eq!(s.len(), 1, "{s:?}");
        // from the last NAV pack in place (2,075,343) to the next (2,198,470)
        assert_eq!((s[0].first_sector, s[0].last_sector), (2_075_344, 2_198_469));
        assert!(s[0].first_sector <= DAMAGE.0 && s[0].last_sector >= DAMAGE.1);
        assert_eq!(s[0].nav_packs, navs.iter().filter(|n| (DAMAGE.0..=DAMAGE.1).contains(&n.sector)).count());
    }

    /// Without the filesystem's list, a copied first NAV pack or a start lost in the damage may mark too much,
    /// never too little.
    #[test]
    fn payback_without_a_filesystem() {
        let (navs, _) = payback();
        let (s, _) = stretches(&navs, &BTreeSet::new(), 2_278_470);
        assert!(s.iter().any(|x| x.first_sector <= DAMAGE.0 && x.last_sector >= DAMAGE.1), "{s:?}");
        assert!(s.iter().all(|x| x.first_sector >= 2_075_344), "{s:?}");
    }

    /// One VOB set after another, each from address 0: nothing misplaced, listed or not. A filesystem entry that
    /// names a wrong start (copy protection) does no harm.
    #[test]
    fn clean() {
        let navs: Vec<Nav> = [(300, 0), (400, 100), (500, 0), (700, 200), (900, 400), (1000, 0)].map(|(sector, lbn)| Nav { sector, lbn }).to_vec();
        assert_eq!(stretches(&navs, &BTreeSet::new(), 1100), (vec![], 3));
        assert_eq!(stretches(&navs, &[300, 500, 800].into(), 1100), (vec![], 3));
        assert_eq!(stretches(&[], &BTreeSet::new(), 1100), (vec![], 0));
    }

    /// Without a filesystem: a VOB set's first NAV pack copied 1234 sectors on, among good ones, is no start.
    #[test]
    fn copied_start() {
        let navs: Vec<Nav> = [(300, 0), (400, 100), (1534, 0), (1634, 100), (1700, 1414), (1800, 1500)].map(|(sector, lbn)| Nav { sector, lbn }).to_vec();
        assert_eq!(stretches(&navs, &BTreeSet::new(), 2000), (vec![Stretch { first_sector: 401, last_sector: 1799, nav_packs: 3 }], 1));
    }

    /// Two stretches far apart stay apart; one that reaches the last NAV pack runs to the image's end; one before
    /// any NAV pack in place starts at the image's start.
    #[test]
    fn bounds() {
        let nav = |sector: u64, lbn: u64| Nav { sector, lbn };
        let l: BTreeSet<u64> = [100].into();
        let mut navs = vec![nav(300, 10), nav(500, 400), nav(700, 99), nav(900, 800), nav(20_000, 19_900), nav(20_200, 7)];
        let (s, sets) = stretches(&navs, &l, 30_000);
        assert_eq!(s.iter().map(|x| (x.first_sector, x.last_sector, x.nav_packs)).collect::<Vec<_>>(), vec![(0, 899, 2), (20_001, 29_999, 1)]);
        assert_eq!(sets, 1);
        // an address larger than the sector is misplaced, not a crash
        navs = vec![nav(100, 0), nav(200, 5000), nav(300, 200)];
        assert_eq!(stretches(&navs, &l, 400).0, vec![Stretch { first_sector: 101, last_sector: 299, nav_packs: 1 }]);
    }

    #[test]
    fn vob_set_files() {
        for p in ["/VIDEO_TS/VIDEO_TS.VOB", "/VIDEO_TS/VTS_01_0.VOB", "/VIDEO_TS/VTS_12_1.VOB", "/video_ts/vts_01_1.vob"] {
            assert!(starts_vob_set(p), "{p}");
        }
        for p in ["/VIDEO_TS/VTS_01_2.VOB", "/VIDEO_TS/VTS_01_0.IFO", "/VIDEO_TS/VIDEO_TS.IFO", "/JACKET_P/J00.VOB"] {
            assert!(!starts_vob_set(p), "{p}");
        }
    }

    #[test]
    fn scans_an_image() {
        let mut nav = vec![0u8; SECTOR];
        nav[14..18].copy_from_slice(&[0, 0, 1, 0xBB]);
        nav[0x26..0x2A].copy_from_slice(&[0, 0, 1, 0xBF]);
        let mut img = vec![0u8; SECTOR * (CHUNK + 10)];
        for (s, lbn) in [(3usize, 0u32), (CHUNK - 1, CHUNK as u32 - 4), (CHUNK + 2, 77)] {
            nav[0x2D..0x31].copy_from_slice(&lbn.to_be_bytes());
            img[s * SECTOR..(s + 1) * SECTOR].copy_from_slice(&nav);
        }
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("disc.iso");
        std::fs::write(&p, img).unwrap();
        let r = check(&p).unwrap();
        assert_eq!((r.sectors, r.nav_packs, r.misplaced_nav_packs), (CHUNK as u64 + 10, 3, 1));
        assert_eq!(r.misplaced, vec![Stretch { first_sector: CHUNK as u64, last_sector: CHUNK as u64 + 9, nav_packs: 1 }]);
        assert!(cli(&[d.path().display().to_string()]).is_err());
    }
}
