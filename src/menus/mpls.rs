//! Blu-ray playlists (BDMV/PLAYLIST/NNNNN.mpls): the clips a playlist plays, its length, chapter marks and its
//! interactive-graphics streams. (owner: ops worker)
//!
//! Layout as in libbluray's src/libbluray/bdnav/mpls_parse.c. Times are 45 kHz ticks.

use anyhow::bail;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IgStream {
    /// The transport stream PID.
    pub pid: u16,
    /// Set when the stream is in a sub-path's clip (not muxed with the play item's video).
    pub subpath: Option<u8>,
}

#[derive(Debug, Clone)]
pub struct PlayItem {
    /// The clip, e.g. "00004" (BDMV/STREAM/00004.m2ts).
    pub clip: String,
    pub in_time: u32,
    pub out_time: u32,
    /// Still mode: 0 none, 1 for `still_time` seconds, 2 infinite.
    pub still_mode: u8,
    pub still_time: u16,
    pub angles: u8,
    pub ig: Vec<IgStream>,
}

#[derive(Debug, Clone)]
pub struct SubPath {
    /// 3 = interactive graphics presentation menu (preloaded IG), 5/6/7 = secondary/PiP streams, ...
    pub kind: u8,
    pub clips: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Playlist {
    pub items: Vec<PlayItem>,
    pub subpaths: Vec<SubPath>,
    /// Entry marks (chapters): (play item, time).
    pub marks: Vec<(u16, u32)>,
}

impl Playlist {
    pub fn seconds(&self) -> f64 {
        self.items.iter().map(|i| i.out_time.saturating_sub(i.in_time) as f64 / 45000.0).sum()
    }

    pub fn has_ig(&self) -> bool {
        self.items.iter().any(|i| !i.ig.is_empty())
    }
}

struct R<'a> {
    d: &'a [u8],
    p: usize,
}

impl R<'_> {
    fn need(&self, n: usize) -> anyhow::Result<()> {
        if self.p + n > self.d.len() {
            bail!("playlist cut short at byte {}", self.p);
        }
        Ok(())
    }
    fn u8(&mut self) -> anyhow::Result<u8> {
        self.need(1)?;
        self.p += 1;
        Ok(self.d[self.p - 1])
    }
    fn u16(&mut self) -> anyhow::Result<u16> {
        self.need(2)?;
        self.p += 2;
        Ok(u16::from_be_bytes([self.d[self.p - 2], self.d[self.p - 1]]))
    }
    fn u32(&mut self) -> anyhow::Result<u32> {
        self.need(4)?;
        self.p += 4;
        Ok(u32::from_be_bytes(self.d[self.p - 4..self.p].try_into().unwrap()))
    }
    fn name(&mut self, n: usize) -> anyhow::Result<String> {
        self.need(n)?;
        self.p += n;
        Ok(String::from_utf8_lossy(&self.d[self.p - n..self.p]).into_owned())
    }
}

/// One stream entry and its attributes; the PID and sub-path of the entry.
fn stream(r: &mut R) -> anyhow::Result<IgStream> {
    let len = r.u8()? as usize;
    let start = r.p;
    let kind = r.u8()?;
    let s = match kind {
        1 => IgStream { pid: r.u16()?, subpath: None },
        2 | 4 => {
            let sp = r.u8()?;
            r.u8()?;
            IgStream { pid: r.u16()?, subpath: Some(sp) }
        }
        3 => {
            let sp = r.u8()?;
            IgStream { pid: r.u16()?, subpath: Some(sp) }
        }
        _ => IgStream { pid: 0, subpath: None },
    };
    r.p = start + len;
    let alen = r.u8()? as usize;
    r.p += alen;
    r.need(0)?;
    Ok(s)
}

fn play_item(r: &mut R) -> anyhow::Result<PlayItem> {
    let len = r.u16()? as usize;
    let start = r.p;
    let clip = r.name(5)?;
    r.name(4)?;
    let flags = r.u16()?;
    let multi_angle = flags & 0x10 != 0;
    r.u8()?; // stc id
    let in_time = r.u32()?;
    let out_time = r.u32()?;
    r.p += 8; // UO mask
    r.u8()?; // random access
    let still_mode = r.u8()?;
    let still_time = r.u16()?;
    let mut angles = 1;
    if multi_angle {
        angles = r.u8()?;
        r.u8()?;
        r.p += 10 * angles.saturating_sub(1) as usize;
    }
    // STN table
    let stn_len = r.u16()? as usize;
    let mut ig = Vec::new();
    if stn_len > 0 {
        r.u16()?;
        let n: Vec<usize> = (0..7).map(|_| r.u8().map(|v| v as usize)).collect::<anyhow::Result<_>>()?;
        r.p += 5;
        let (video, audio, pg, num_ig, pip_pg) = (n[0], n[1], n[2], n[3], n[6]);
        for _ in 0..video + audio + pg + pip_pg {
            stream(r)?;
        }
        for _ in 0..num_ig {
            ig.push(stream(r)?);
        }
    }
    r.p = start + len;
    Ok(PlayItem { clip, in_time, out_time, still_mode, still_time, angles, ig })
}

pub fn parse(d: &[u8]) -> anyhow::Result<Playlist> {
    if d.len() < 20 || &d[..4] != b"MPLS" {
        bail!("not a playlist (no MPLS header)");
    }
    let be = |p: usize| u32::from_be_bytes(d[p..p + 4].try_into().unwrap()) as usize;
    let (list, mark) = (be(8), be(12));
    let mut r = R { d, p: list };
    r.u32()?;
    r.u16()?;
    let items = r.u16()? as usize;
    let subs = r.u16()? as usize;
    let mut pl = Playlist { items: Vec::new(), subpaths: Vec::new(), marks: Vec::new() };
    for _ in 0..items {
        pl.items.push(play_item(&mut r)?);
    }
    for _ in 0..subs {
        let len = r.u32()? as usize;
        let start = r.p;
        r.u8()?;
        let kind = r.u8()?;
        r.u16()?;
        r.u8()?;
        let n = r.u8()? as usize;
        let mut clips = Vec::new();
        for _ in 0..n {
            let l = r.u16()? as usize;
            let s = r.p;
            clips.push(r.name(5)?);
            r.p = s + l;
        }
        pl.subpaths.push(SubPath { kind, clips });
        r.p = start + len;
    }
    let mut r = R { d, p: mark };
    r.u32()?;
    let n = r.u16()? as usize;
    for _ in 0..n {
        r.u8()?;
        let kind = r.u8()?;
        let item = r.u16()?;
        let t = r.u32()?;
        r.u16()?;
        r.u32()?;
        if kind == 1 {
            pl.marks.push((item, t));
        }
    }
    Ok(pl)
}
