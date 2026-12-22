//! Blu-ray interactive graphics (IG): the menu pages, button groups, buttons and their pictures in a clip's IG
//! stream. (owner: ops worker)
//!
//! An m2ts clip is 192-byte packets (4-byte arrival time + 188-byte TS packet); the IG stream is on a PID of
//! 0x1400-0x141F. Its PES packets carry segments (type u8, length u16): 0x14 palette (PDS), 0x15 object (ODS,
//! a run-length coded bitmap), 0x18 interactive composition (ICS: pages, button overlap groups (BOGs), buttons
//! with their normal/selected/activated pictures and navigation commands), 0x80 end of display set. Layout as
//! in libbluray's src/libbluray/decoders/ig_decode.c and pg_decode.c.

// Every field of the format is kept: the page drawing (objects, palettes, effects, button states) reads them
// once there is an HDMV disc to build it against (see docs/dvd-menus.md, Blu-ray).
#![allow(dead_code)]

use super::mobj::Cmd;
use anyhow::bail;
use std::collections::BTreeMap;

pub const TS: usize = 192;

/// A PES packet's payload with its PTS (90 kHz).
pub type Pes = (Option<u64>, Vec<u8>);

/// PES payloads of one PID, and the first PTS of any PES in the data.
pub fn pes(data: &[u8], pid: u16) -> (Vec<Pes>, Option<u64>) {
    let mut out: Vec<Pes> = Vec::new();
    let mut cur: Option<Vec<u8>> = None;
    let mut first_pts: Option<u64> = None;
    let flush = |cur: &mut Option<Vec<u8>>, out: &mut Vec<Pes>| {
        if let Some(b) = cur.take()
            && let Some(p) = pes_payload(&b)
        {
            out.push(p);
        }
    };
    for pkt in data.chunks_exact(TS) {
        let t = &pkt[4..];
        if t[0] != 0x47 {
            continue;
        }
        let p = (((t[1] & 0x1f) as u16) << 8) | t[2] as u16;
        let start = t[1] & 0x40 != 0;
        let afc = (t[3] >> 4) & 3;
        if afc & 1 == 0 {
            continue;
        }
        let mut off = 4;
        if afc & 2 != 0 {
            off += 1 + t[4] as usize;
        }
        if off >= 188 {
            continue;
        }
        let payload = &t[off..];
        if start && first_pts.is_none() && payload.len() > 14 && payload[..3] == [0, 0, 1] && payload[7] & 0x80 != 0 {
            first_pts = Some(pts(&payload[9..14]));
        }
        if p != pid {
            continue;
        }
        if start {
            flush(&mut cur, &mut out);
            cur = Some(payload.to_vec());
        } else if let Some(c) = cur.as_mut() {
            c.extend_from_slice(payload);
        }
    }
    flush(&mut cur, &mut out);
    (out, first_pts)
}

fn pts(b: &[u8]) -> u64 {
    (((b[0] >> 1) & 7) as u64) << 30 | (b[1] as u64) << 22 | ((b[2] >> 1) as u64) << 15 | (b[3] as u64) << 7 | (b[4] >> 1) as u64
}

fn pes_payload(b: &[u8]) -> Option<Pes> {
    if b.len() < 9 || b[..3] != [0, 0, 1] {
        return None;
    }
    let hl = b[8] as usize;
    let p = (b[7] & 0x80 != 0 && b.len() >= 14).then(|| pts(&b[9..14]));
    let len = u16::from_be_bytes([b[4], b[5]]) as usize;
    let end = if len == 0 { b.len() } else { (6 + len).min(b.len()) };
    (9 + hl <= end).then(|| (p, b[9 + hl..end].to_vec()))
}

/// Which IG PIDs a clip has data on (looking at its start).
pub fn ig_pids(data: &[u8]) -> Vec<u16> {
    let mut seen = std::collections::BTreeSet::new();
    for pkt in data.chunks_exact(TS) {
        let t = &pkt[4..];
        if t[0] == 0x47 {
            let p = (((t[1] & 0x1f) as u16) << 8) | t[2] as u16;
            if (0x1400..0x1420).contains(&p) {
                seen.insert(p);
            }
        }
    }
    seen.into_iter().collect()
}

// ---------------------------------------------------------------- segments

#[derive(Debug, Clone, Default)]
pub struct Window {
    pub id: u8,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

#[derive(Debug, Clone, Default)]
pub struct CompObject {
    pub object: u16,
    pub window: u8,
    pub x: u16,
    pub y: u16,
}

#[derive(Debug, Clone, Default)]
pub struct Effect {
    /// 90 kHz ticks.
    pub duration: u32,
    pub palette: u8,
    pub objects: Vec<CompObject>,
}

#[derive(Debug, Clone, Default)]
pub struct Effects {
    pub windows: Vec<Window>,
    pub effects: Vec<Effect>,
}

impl Effects {
    pub fn seconds(&self) -> f64 {
        self.effects.iter().map(|e| e.duration as f64).sum::<f64>() / 90000.0
    }
}

/// One button state's pictures: objects `start..=end` (an animation), 0xFFFF = none.
#[derive(Debug, Clone, Copy, Default)]
pub struct State {
    pub start: u16,
    pub end: u16,
}

#[derive(Debug, Clone)]
pub struct Button {
    pub id: u16,
    pub numeric: u16,
    pub auto: bool,
    pub x: u16,
    pub y: u16,
    /// Neighbours: up, down, left, right.
    pub nav: [u16; 4],
    pub normal: State,
    pub selected: State,
    pub activated: State,
    pub cmds: Vec<Cmd>,
}

#[derive(Debug, Clone)]
pub struct Bog {
    pub default_button: u16,
    pub buttons: Vec<Button>,
}

#[derive(Debug, Clone)]
pub struct Page {
    pub id: u8,
    pub version: u8,
    pub in_effects: Effects,
    pub out_effects: Effects,
    pub default_selected: u16,
    pub default_activated: u16,
    pub palette: u8,
    pub bogs: Vec<Bog>,
}

#[derive(Debug, Clone)]
pub struct Ics {
    pub width: u16,
    pub height: u16,
    pub number: u16,
    /// 0 normal, 1 acquisition point, 2 epoch start.
    pub state: u8,
    /// 0 multiplexed with the video, 1 preloaded (out of mux).
    pub stream_model: u8,
    /// 0 always-on menu, 1 pop-up menu.
    pub ui_model: u8,
    pub pages: Vec<Page>,
}

struct B<'a> {
    d: &'a [u8],
    p: usize,
}

impl B<'_> {
    fn need(&self, n: usize) -> anyhow::Result<()> {
        if self.p + n > self.d.len() {
            bail!("IG segment cut short at byte {}", self.p);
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
    fn u24(&mut self) -> anyhow::Result<u32> {
        self.need(3)?;
        self.p += 3;
        Ok(u32::from_be_bytes([0, self.d[self.p - 3], self.d[self.p - 2], self.d[self.p - 1]]))
    }
    fn skip(&mut self, n: usize) -> anyhow::Result<()> {
        self.need(n)?;
        self.p += n;
        Ok(())
    }
}

fn effects(b: &mut B) -> anyhow::Result<Effects> {
    let mut e = Effects::default();
    let nw = b.u8()?;
    for _ in 0..nw {
        e.windows.push(Window { id: b.u8()?, x: b.u16()?, y: b.u16()?, w: b.u16()?, h: b.u16()? });
    }
    let ne = b.u8()?;
    for _ in 0..ne {
        let duration = b.u24()?;
        let palette = b.u8()?;
        let n = b.u8()?;
        let mut objects = Vec::new();
        for _ in 0..n {
            objects.push(comp_object(b)?);
        }
        e.effects.push(Effect { duration, palette, objects });
    }
    Ok(e)
}

fn comp_object(b: &mut B) -> anyhow::Result<CompObject> {
    let object = b.u16()?;
    let window = b.u8()?;
    let flags = b.u8()?;
    let (x, y) = (b.u16()?, b.u16()?);
    if flags & 0x40 != 0 {
        b.skip(8)?; // crop rectangle
    }
    Ok(CompObject { object, window, x, y })
}

fn button(b: &mut B) -> anyhow::Result<Button> {
    let id = b.u16()?;
    let numeric = b.u16()?;
    let auto = b.u8()? & 0x80 != 0;
    let (x, y) = (b.u16()?, b.u16()?);
    let nav = [b.u16()?, b.u16()?, b.u16()?, b.u16()?];
    let normal = State { start: b.u16()?, end: b.u16()? };
    b.u8()?; // repeat
    b.u8()?; // sound
    let selected = State { start: b.u16()?, end: b.u16()? };
    b.u8()?; // repeat
    b.u8()?; // sound
    let activated = State { start: b.u16()?, end: b.u16()? };
    let n = b.u16()? as usize;
    b.need(12 * n)?;
    let cmds = (0..n).map(|i| Cmd::parse(&b.d[b.p + 12 * i..b.p + 12 * i + 12])).collect();
    b.p += 12 * n;
    Ok(Button { id, numeric, auto, x, y, nav, normal, selected, activated, cmds })
}

/// The interactive composition (after the video, composition and sequence descriptors and its length).
fn composition(d: &[u8], width: u16, height: u16, number: u16, state: u8) -> anyhow::Result<Ics> {
    let mut b = B { d, p: 0 };
    let m = b.u8()?;
    let stream_model = m >> 7;
    let ui_model = (m >> 6) & 1;
    if stream_model == 0 {
        b.skip(10)?; // composition and selection time-out PTS
    }
    b.u24()?; // user time-out
    let np = b.u8()?;
    let mut pages = Vec::new();
    for _ in 0..np {
        let id = b.u8()?;
        let version = b.u8()?;
        b.skip(8)?; // UO mask
        let in_effects = effects(&mut b)?;
        let out_effects = effects(&mut b)?;
        b.u8()?; // animation frame rate
        let default_selected = b.u16()?;
        let default_activated = b.u16()?;
        let palette = b.u8()?;
        let nb = b.u8()?;
        let mut bogs = Vec::new();
        for _ in 0..nb {
            let default_button = b.u16()?;
            let n = b.u8()?;
            let mut buttons = Vec::new();
            for _ in 0..n {
                buttons.push(button(&mut b)?);
            }
            bogs.push(Bog { default_button, buttons });
        }
        pages.push(Page { id, version, in_effects, out_effects, default_selected, default_activated, palette, bogs });
    }
    Ok(Ics { width, height, number, state, stream_model, ui_model, pages })
}

/// A bitmap: palette indices, `w` x `h`.
#[derive(Debug, Clone)]
pub struct Object {
    pub w: u16,
    pub h: u16,
    pub pixels: Vec<u8>,
}

/// Run-length decoding of a PG/IG object (libbluray's pg_decode.c / rle).
pub fn rle(d: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h];
    let (mut x, mut y, mut i) = (0usize, 0usize, 0usize);
    let mut put = |x: &mut usize, y: usize, n: usize, c: u8| {
        for _ in 0..n {
            if *x < w && y < h {
                out[y * w + *x] = c;
            }
            *x += 1;
        }
    };
    while i < d.len() && y < h {
        let b = d[i];
        i += 1;
        if b != 0 {
            put(&mut x, y, 1, b);
            continue;
        }
        let Some(&f) = d.get(i) else { break };
        i += 1;
        if f == 0 {
            x = 0;
            y += 1;
            continue;
        }
        let long = f & 0x40 != 0;
        let mut n = (f & 0x3f) as usize;
        if long {
            let Some(&l) = d.get(i) else { break };
            i += 1;
            n = n << 8 | l as usize;
        }
        let c = if f & 0x80 != 0 {
            let Some(&c) = d.get(i) else { break };
            i += 1;
            c
        } else {
            0
        };
        put(&mut x, y, n, c);
    }
    out
}

/// A palette: entry -> (Y, Cr, Cb, alpha).
pub type Palette = BTreeMap<u8, [u8; 4]>;

/// One menu: an interactive composition with the palettes and objects of its epoch, and when it shows.
#[derive(Debug, Clone)]
pub struct Menu {
    pub pid: u16,
    pub ics: Ics,
    /// PTS of the composition, seconds from the clip's first PTS.
    pub at_s: f64,
    pub palettes: BTreeMap<u8, Palette>,
    pub objects: BTreeMap<u16, Object>,
}

/// The distinct menus (interactive compositions) of an IG stream, each with the palettes and objects defined
/// in its epoch up to its end of display set.
pub fn menus(data: &[u8], pid: u16) -> anyhow::Result<Vec<Menu>> {
    let (packets, first) = pes(data, pid);
    let first = first.unwrap_or(0);
    let mut out: Vec<Menu> = Vec::new();
    let mut palettes: BTreeMap<u8, Palette> = BTreeMap::new();
    let mut objects: BTreeMap<u16, Object> = BTreeMap::new();
    let mut partial: BTreeMap<u16, (u16, u16, usize, Vec<u8>)> = BTreeMap::new();
    // An ICS being put together from its fragments: width, height, number, state, length, bytes, PTS.
    type IcsBuf = (u16, u16, u16, u8, usize, Vec<u8>, u64);
    let mut ics_buf: Option<IcsBuf> = None;
    let mut done_ics: Option<(Ics, u64)> = None;
    let mut seen: Vec<(u16, u8, Vec<u8>)> = Vec::new();
    for (p, payload) in packets {
        let mut b = B { d: &payload, p: 0 };
        while b.p + 3 <= payload.len() {
            let kind = b.u8()?;
            let len = b.u16()? as usize;
            if b.p + len > payload.len() {
                break;
            }
            let seg = &payload[b.p..b.p + len];
            b.p += len;
            match kind {
                0x14 if seg.len() >= 2 => {
                    let pal = palettes.entry(seg[0]).or_default();
                    for e in seg[2..].chunks_exact(5) {
                        pal.insert(e[0], [e[1], e[2], e[3], e[4]]);
                    }
                }
                0x15 if seg.len() >= 4 => {
                    let id = u16::from_be_bytes([seg[0], seg[1]]);
                    let seq = seg[3];
                    if seq & 0x80 != 0 && seg.len() >= 11 {
                        let len = u32::from_be_bytes([0, seg[4], seg[5], seg[6]]) as usize;
                        let w = u16::from_be_bytes([seg[7], seg[8]]);
                        let h = u16::from_be_bytes([seg[9], seg[10]]);
                        partial.insert(id, (w, h, len.saturating_sub(4), seg[11..].to_vec()));
                    } else if let Some(e) = partial.get_mut(&id) {
                        e.3.extend_from_slice(&seg[4..]);
                    }
                    if seq & 0x40 != 0 && let Some((w, h, _, rl)) = partial.remove(&id) {
                        objects.insert(id, Object { w, h, pixels: rle(&rl, w as usize, h as usize) });
                    }
                }
                0x18 if seg.len() >= 9 => {
                    let w = u16::from_be_bytes([seg[0], seg[1]]);
                    let h = u16::from_be_bytes([seg[2], seg[3]]);
                    let number = u16::from_be_bytes([seg[5], seg[6]]);
                    let state = seg[7] >> 6;
                    let seq = seg[8];
                    if state == 2 && seq & 0x80 != 0 {
                        // epoch start: earlier objects and palettes are gone
                        palettes.clear();
                        objects.clear();
                    }
                    if seq & 0x80 != 0 && seg.len() >= 12 {
                        let len = u32::from_be_bytes([0, seg[9], seg[10], seg[11]]) as usize;
                        ics_buf = Some((w, h, number, state, len, seg[12..].to_vec(), p.unwrap_or(first)));
                    } else if let Some(c) = ics_buf.as_mut() {
                        c.5.extend_from_slice(&seg[9..]);
                    }
                    if seq & 0x40 != 0 && let Some((w, h, number, state, _, d, at)) = ics_buf.take() {
                        let dup = seen.iter().any(|s| s.0 == number && s.2 == d) || seen.iter().any(|s| s.2 == d);
                        if !dup {
                            seen.push((number, state, d.clone()));
                            done_ics = Some((composition(&d, w, h, number, state)?, at));
                        }
                    }
                }
                0x80 => {
                    if let Some((ics, at)) = done_ics.take() {
                        out.push(Menu {
                            pid,
                            ics,
                            at_s: at.saturating_sub(first) as f64 / 90000.0,
                            palettes: palettes.clone(),
                            objects: objects.clone(),
                        });
                    }
                }
                _ => {}
            }
        }
    }
    Ok(out)
}

/// Y'CbCr (BT.709, as HD menus are) to RGB.
pub fn rgb709(y: u8, cr: u8, cb: u8) -> [u8; 3] {
    let (y, cr, cb) = (1.164 * (y as f64 - 16.0), cr as f64 - 128.0, cb as f64 - 128.0);
    let f = |v: f64| v.round().clamp(0.0, 255.0) as u8;
    [f(y + 1.793 * cr), f(y - 0.213 * cb - 0.533 * cr), f(y + 2.112 * cb)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rle_lines() {
        // 3 pixels of colour 5 (long form), one pixel 7, 2 pixels of 0, end of line; one pixel 1.
        let d = [0x00, 0x83, 0x05, 0x07, 0x00, 0x02, 0x00, 0x00, 0x01, 0x00, 0x00];
        let px = rle(&d, 6, 2);
        assert_eq!(px, vec![5, 5, 5, 7, 0, 0, 1, 0, 0, 0, 0, 0]);
        // 70 pixels of colour 2: 11LLLLLL LLLLLLLL CCCCCCCC
        let px = rle(&[0x00, 0xc0, 70, 2, 0x00, 0x00], 70, 1);
        assert!(px.iter().all(|&c| c == 2));
    }
}
