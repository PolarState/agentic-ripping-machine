//! Blu-ray index.bdmv: which kind of program runs the disc's menus. (owner: ops worker)
//!
//! index.bdmv (BDMV/index.bdmv, never encrypted) lists the first-playback object, the top-menu object and one
//! object per title; each is an HDMV movie object (an index into MovieObject.bdmv, navigation commands with IG
//! menus in the clips) or a BD-J object (BDMV/BDJO/NNNNN.bdjo, a Java Xlet). The menus a viewer sees come from
//! the first-playback and top-menu objects, so their kind is the disc's menu kind. Layout as in libbluray's
//! src/libbluray/bdnav/index_parse.c.

use anyhow::bail;
use serde::Serialize;

/// One index entry's object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Object {
    /// An HDMV movie object: its number in MovieObject.bdmv.
    Hdmv { movie_object: u16 },
    /// A BD-J object: the BDJO file name (BDMV/BDJO/<name>.bdjo).
    Bdj { bdjo: String },
    /// No object (an unused first-playback or top-menu entry).
    None,
}

#[derive(Debug, Clone, Serialize)]
pub struct Index {
    pub first_play: Object,
    pub top_menu: Object,
    pub titles: Vec<Object>,
}

impl Index {
    /// The kind of the disc's menus: that of the top menu, else of the first playback; "bd-j" when either is
    /// BD-J (a BD-J first play owns the disc even if the top-menu entry names an HDMV object), "none" if neither.
    pub fn menu_kind(&self) -> &'static str {
        if matches!(self.first_play, Object::Bdj { .. }) || matches!(self.top_menu, Object::Bdj { .. }) {
            return "bd-j";
        }
        match (&self.top_menu, &self.first_play) {
            (Object::Hdmv { .. }, _) | (_, Object::Hdmv { .. }) => "hdmv",
            _ => "none",
        }
    }

    /// How many titles are of each kind: (hdmv, bd-j).
    pub fn title_kinds(&self) -> (usize, usize) {
        let h = self.titles.iter().filter(|o| matches!(o, Object::Hdmv { .. })).count();
        let j = self.titles.iter().filter(|o| matches!(o, Object::Bdj { .. })).count();
        (h, j)
    }
}

/// An entry's 12 bytes: object type in the top 2 bits of byte 0 (1 HDMV, 2 BD-J); HDMV: the movie object id at
/// bytes 6-7; BD-J: the 5-character BDJO name at bytes 6-10.
fn object(b: &[u8]) -> Object {
    match b[0] >> 6 {
        1 => Object::Hdmv { movie_object: u16::from_be_bytes([b[6], b[7]]) },
        2 => Object::Bdj { bdjo: String::from_utf8_lossy(&b[6..11]).trim_end_matches('\0').to_string() },
        _ => Object::None,
    }
}

pub fn parse(d: &[u8]) -> anyhow::Result<Index> {
    if d.len() < 12 || &d[..4] != b"INDX" {
        bail!("not an index.bdmv (no INDX header)");
    }
    let start = u32::from_be_bytes([d[8], d[9], d[10], d[11]]) as usize;
    // indexes(): u32 length, first playback (12), top menu (12), u16 title count, 12 bytes a title
    let p = start + 4;
    if d.len() < p + 26 {
        bail!("index.bdmv cut short");
    }
    let n = u16::from_be_bytes([d[p + 24], d[p + 25]]) as usize;
    let t = p + 26;
    if d.len() < t + 12 * n {
        bail!("index.bdmv cut short: {n} titles");
    }
    Ok(Index {
        first_play: object(&d[p..p + 12]),
        top_menu: object(&d[p + 12..p + 24]),
        titles: (0..n).map(|i| object(&d[t + 12 * i..t + 12 * i + 12])).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Dune: Part Two's index.bdmv (DUNE_PART_TWO-20261221-0246, 276 bytes).
    const DUNE: &[u8] = include_bytes!("../../tests/fixtures/menus/dune_part_two.index.bdmv");
    /// E.T.'s (ET_DOM-20261221-0459, 1080 bytes).
    const ET: &[u8] = include_bytes!("../../tests/fixtures/menus/et_dom.index.bdmv");

    #[test]
    fn dune_part_two_is_bd_j() {
        let i = parse(DUNE).unwrap();
        assert_eq!(i.first_play, Object::Bdj { bdjo: "00000".into() });
        assert_eq!(i.top_menu, Object::Bdj { bdjo: "00000".into() });
        assert_eq!(i.titles.len(), 11);
        assert_eq!(i.titles[9], Object::Hdmv { movie_object: 3 });
        assert_eq!(i.title_kinds(), (8, 3));
        assert_eq!(i.menu_kind(), "bd-j");
    }

    #[test]
    fn et_is_bd_j() {
        let i = parse(ET).unwrap();
        assert_eq!(i.first_play, Object::Bdj { bdjo: "00002".into() });
        assert_eq!(i.top_menu, Object::Bdj { bdjo: "00000".into() });
        assert_eq!(i.titles.len(), 81);
        assert_eq!(i.title_kinds(), (2, 79));
        assert_eq!(i.menu_kind(), "bd-j");
    }

    #[test]
    fn an_hdmv_disc() {
        let mut d = DUNE.to_vec();
        let p = u32::from_be_bytes([d[8], d[9], d[10], d[11]]) as usize + 4;
        for e in [p, p + 12] {
            d[e..e + 12].fill(0);
            d[e] = 0x40;
            d[e + 7] = 1;
        }
        let i = parse(&d).unwrap();
        assert_eq!(i.top_menu, Object::Hdmv { movie_object: 1 });
        assert_eq!(i.menu_kind(), "hdmv");
        assert!(parse(b"MOBJ0200").is_err());
    }
}
