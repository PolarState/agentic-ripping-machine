//! What a menu VOB carries besides the picture: the NAV packs' presentation control information (PCI) with the
//! buttons, and the subpicture units (SPUs) that draw the button highlights, decoded to a 2-bit bitmap.
//! Layouts as in the DVD-Video format (libdvdread's nav_types.h / nav_read.c).

use super::ifo::{be16, be32};

/// One button of a highlight: rectangle in the coded picture, colour set, neighbours and command.
#[derive(Debug, Clone, PartialEq)]
pub struct Button {
    /// 1-based button number.
    pub n: u8,
    /// x0, y0, x1, y1 inclusive.
    pub rect: [u16; 4],
    /// Colour set 1-3 (0: none).
    pub color: u8,
    /// Auto action: activated as soon as it is selected.
    pub auto: bool,
    pub up: u8,
    pub down: u8,
    pub left: u8,
    pub right: u8,
    pub cmd: [u8; 8],
}

/// Highlight information from a NAV pack.
#[derive(Debug, Clone, PartialEq)]
pub struct Highlight {
    /// 1: new; 2: same as the previous VOBU; 3: same except the commands.
    pub status: u16,
    pub start_ptm: u32,
    pub end_ptm: u32,
    /// Button groups (1-3) and each group's display type (0 normal 4:3, 1 wide, 2 letterbox, 4 pan-scan).
    pub groups: u8,
    pub group_types: [u8; 3],
    pub offset: u8,
    pub forced_select: u8,
    pub forced_action: u8,
    /// Colour sets 1-3 as (select, action) words: colours e2 e1 p b in the high 16 bits, contrasts in the low.
    pub colors: [[u32; 2]; 3],
    /// The buttons of the group shown on a 4:3 or 16:9 screen without letterbox or pan-scan.
    pub buttons: Vec<Button>,
    /// Which button group they are (0-based).
    pub group: u8,
}

/// The PCI of a NAV pack.
#[derive(Debug, Clone, PartialEq)]
pub struct Pci {
    /// Sector of this NAV pack on the disc (absolute).
    pub lbn: u32,
    pub vobu_s_ptm: u32,
    pub vobu_e_ptm: u32,
    pub highlight: Option<Highlight>,
}

fn pts(h: &[u8]) -> u32 {
    let v = ((h[0] as u64 >> 1) & 7) << 30 | (h[1] as u64) << 22 | ((h[2] as u64) >> 1) << 15 | (h[3] as u64) << 7 | (h[4] as u64) >> 1;
    v as u32
}

/// A PES packet in a pack: stream id, its PTS (if it carries one) and payload.
pub struct Pes<'a> {
    pub stream: u8,
    pub pts: Option<u32>,
    pub payload: &'a [u8],
}

/// The PES packets of one 2048-byte pack (an MPEG-2 program stream pack, as on DVD).
pub fn packets(sector: &[u8]) -> Vec<Pes<'_>> {
    let mut out = Vec::new();
    if sector.len() < 14 || sector[..4] != [0, 0, 1, 0xBA] {
        return out;
    }
    let mut at = 14 + (sector[13] & 7) as usize;
    while at + 6 <= sector.len() && sector[at..at + 3] == [0, 0, 1] {
        let id = sector[at + 3];
        let len = be16(sector, at + 4) as usize;
        let end = (at + 6 + len).min(sector.len());
        let body = &sector[at + 6..end];
        let (p, payload) = match id {
            0xBD | 0xC0..=0xEF if body.len() >= 3 && body[0] & 0xC0 == 0x80 => {
                let hl = body[2] as usize;
                let p = (body[1] & 0x80 != 0 && body.len() >= 8).then(|| pts(&body[3..8]));
                (p, body.get(3 + hl..).unwrap_or(&[]))
            }
            _ => (None, body),
        };
        out.push(Pes { stream: id, pts: p, payload });
        at = end;
    }
    out
}

/// The PCI of a NAV pack, None if the sector is not one.
pub fn pci(sector: &[u8]) -> Option<Pci> {
    let p = packets(sector).into_iter().find(|p| p.stream == 0xBF && p.payload.first() == Some(&0))?;
    parse_pci(&p.payload[1..])
}

/// The VOBU's last sector relative to this NAV pack (the DSI's VOBU_EA), None if the sector is not one.
pub fn vobu_end(sector: &[u8]) -> Option<u32> {
    let p = packets(sector).into_iter().find(|p| p.stream == 0xBF && p.payload.first() == Some(&1))?;
    Some(be32(&p.payload[1..], 8))
}

/// PCI data (from pci_gi on).
pub fn parse_pci(d: &[u8]) -> Option<Pci> {
    if d.len() < 0x8E + 36 * 18 {
        return None;
    }
    let mut out = Pci { lbn: be32(d, 0), vobu_s_ptm: be32(d, 0x0C), vobu_e_ptm: be32(d, 0x10), highlight: None };
    let h = &d[0x60..];
    let status = be16(h, 0);
    if status == 0 {
        return Some(out);
    }
    let md = be16(h, 14);
    let groups = ((md >> 12) & 3) as u8;
    let group_types = [((md >> 8) & 7) as u8, ((md >> 4) & 7) as u8, (md & 7) as u8];
    let n = h[17].min(36);
    let mut colors = [[0u32; 2]; 3];
    for (i, c) in colors.iter_mut().enumerate() {
        *c = [be32(h, 22 + i * 8), be32(h, 22 + i * 8 + 4)];
    }
    // With several groups the 36 entries are split evenly; take the group for a plain 4:3 or 16:9 picture.
    let per = match groups {
        2 => 18,
        3 => 12,
        _ => 36,
    };
    let group = if groups > 1 {
        (0..groups as usize).find(|&g| group_types[g] <= 1).unwrap_or(0) as u8
    } else {
        0
    };
    let mut buttons = Vec::new();
    for i in 0..(n as usize).min(per) {
        let b = &h[0x2E + (group as usize * per + i) * 18..];
        let x = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        let y = (b[3] as u32) << 16 | (b[4] as u32) << 8 | b[5] as u32;
        buttons.push(Button {
            n: i as u8 + 1,
            color: (x >> 22) as u8,
            rect: [((x >> 12) & 0x3ff) as u16, ((y >> 12) & 0x3ff) as u16, (x & 0x3ff) as u16, (y & 0x3ff) as u16],
            auto: (y >> 22) & 3 == 1,
            up: b[6] & 0x3f,
            down: b[7] & 0x3f,
            left: b[8] & 0x3f,
            right: b[9] & 0x3f,
            cmd: b[10..18].try_into().unwrap(),
        });
    }
    out.highlight = Some(Highlight {
        status,
        start_ptm: be32(h, 2),
        end_ptm: be32(h, 6),
        groups,
        group_types,
        offset: h[16],
        forced_select: h[20],
        forced_action: h[21],
        colors,
        buttons,
        group,
    });
    Some(out)
}

/// A subpicture unit decoded: a bitmap of 2-bit pixel codes (0 background, 1 pattern, 2/3 emphasis) at
/// (x, y), with its colour and contrast nibbles for codes 0-3.
#[derive(Debug, Clone, PartialEq)]
pub struct Spu {
    pub pts: u32,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub pixels: Vec<u8>,
    /// Palette index per pixel code 0-3.
    pub color: [u8; 4],
    /// Contrast 0 (transparent) - 15 (opaque) per pixel code.
    pub alpha: [u8; 4],
    /// Shown only when forced (FSTA_DSP): a menu highlight layer.
    pub forced: bool,
}

/// Collects the PES payloads of one subpicture stream into whole SPUs.
#[derive(Default)]
pub struct SpuCollector {
    buf: Vec<u8>,
    pts: u32,
    pub units: Vec<(u32, Vec<u8>)>,
}

impl SpuCollector {
    pub fn push(&mut self, pts: Option<u32>, payload: &[u8]) {
        if self.buf.is_empty() {
            match pts {
                Some(p) => self.pts = p,
                None => return, // the middle of a unit whose start we did not see
            }
        }
        self.buf.extend_from_slice(payload);
        let size = be16(&self.buf, 0) as usize;
        if size >= 4 && self.buf.len() >= size {
            let unit: Vec<u8> = self.buf.drain(..).take(size).collect();
            self.units.push((self.pts, unit));
        } else if size < 4 {
            self.buf.clear();
        }
    }
}

fn nibble(d: &[u8], pos: &mut usize) -> u32 {
    let b = d.get(*pos / 2).copied().unwrap_or(0);
    let v = if (*pos).is_multiple_of(2) { b >> 4 } else { b & 15 };
    *pos += 1;
    v as u32
}

/// Run-length decode one field's lines (every second line from `first`) from nibble offset `start`.
fn field(d: &[u8], start: usize, w: usize, h: usize, first: usize, out: &mut [u8]) {
    let mut pos = start * 2;
    let mut y = first;
    while y < h {
        let mut x = 0;
        while x < w {
            let mut v = nibble(d, &mut pos);
            if v < 0x4 {
                v = v << 4 | nibble(d, &mut pos);
                if v < 0x10 {
                    v = v << 4 | nibble(d, &mut pos);
                    if v < 0x40 {
                        v = v << 4 | nibble(d, &mut pos);
                    }
                }
            }
            let code = (v & 3) as u8;
            let mut run = (v >> 2) as usize;
            if run == 0 {
                run = w - x; // to the end of the line
            }
            let run = run.min(w - x);
            out[y * w + x..y * w + x + run].fill(code);
            x += run;
            if pos / 2 >= d.len() {
                return;
            }
        }
        pos += pos % 2; // lines start on a byte
        y += 2;
    }
}

/// Decode a whole SPU (its first display control sequence; a menu's has one).
pub fn decode_spu(pts: u32, d: &[u8]) -> Option<Spu> {
    if d.len() < 4 {
        return None;
    }
    let mut at = be16(d, 2) as usize;
    let (mut color, mut alpha) = ([0u8; 4], [0u8; 4]);
    let (mut area, mut offs) = (None, None);
    let mut forced = false;
    let mut seen = 0;
    loop {
        if at + 4 > d.len() || seen > 16 {
            break;
        }
        seen += 1;
        let next = be16(d, at + 2) as usize;
        let mut i = at + 4;
        while i < d.len() {
            let c = d[i];
            i += 1;
            match c {
                0x00 => forced = true,
                0x01 | 0x02 => {}
                0x03 if i + 2 <= d.len() => {
                    color = [d[i + 1] & 15, d[i + 1] >> 4, d[i] & 15, d[i] >> 4];
                    i += 2;
                }
                0x04 if i + 2 <= d.len() => {
                    alpha = [d[i + 1] & 15, d[i + 1] >> 4, d[i] & 15, d[i] >> 4];
                    i += 2;
                }
                0x05 if i + 6 <= d.len() => {
                    let a = &d[i..i + 6];
                    let x1 = (a[0] as u16) << 4 | (a[1] as u16) >> 4;
                    let x2 = ((a[1] as u16) & 15) << 8 | a[2] as u16;
                    let y1 = (a[3] as u16) << 4 | (a[4] as u16) >> 4;
                    let y2 = ((a[4] as u16) & 15) << 8 | a[5] as u16;
                    area = Some((x1, y1, x2, y2));
                    i += 6;
                }
                0x06 if i + 4 <= d.len() => {
                    offs = Some((be16(d, i) as usize, be16(d, i + 2) as usize));
                    i += 4;
                }
                0x07 if i + 2 <= d.len() => {
                    i += be16(d, i) as usize; // CHG_COLCON: its size includes the size word
                }
                _ => break, // 0xff ends the sequence
            }
        }
        if next == at || area.is_some() && offs.is_some() {
            break;
        }
        at = next;
    }
    let (x1, y1, x2, y2) = area?;
    let (top, bottom) = offs?;
    if x2 < x1 || y2 < y1 {
        return None;
    }
    let (w, h) = ((x2 - x1 + 1) as usize, (y2 - y1 + 1) as usize);
    if w > 1024 || h > 1024 {
        return None;
    }
    let mut pixels = vec![0u8; w * h];
    field(d, top, w, h, 0, &mut pixels);
    field(d, bottom, w, h, 1, &mut pixels);
    Some(Spu { pts, x: x1, y: y1, w: w as u16, h: h as u16, pixels, color, alpha, forced })
}

/// A palette entry (Y, Cr, Cb) as RGB (BT.601, studio range).
pub fn ycrcb_rgb(c: [u8; 3]) -> [u8; 3] {
    let (y, cr, cb) = (c[0] as f64 - 16.0, c[1] as f64 - 128.0, c[2] as f64 - 128.0);
    let f = |v: f64| v.round().clamp(0.0, 255.0) as u8;
    [f(1.164 * y + 1.596 * cr), f(1.164 * y - 0.813 * cr - 0.392 * cb), f(1.164 * y + 2.017 * cb)]
}

/// A colour-set word as (colour, contrast) nibbles for pixel codes 0-3.
pub fn color_set(word: u32) -> ([u8; 4], [u8; 4]) {
    let n = |s: u32| ((word >> s) & 15) as u8;
    ([n(16), n(20), n(24), n(28)], [n(0), n(4), n(8), n(12)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rle_decodes_runs_and_line_fill() {
        // 2x... a 4-pixel-wide, 2-line SPU: line 0 = run 2 of code 1 then fill with code 2; line 1 = fill code 3.
        // Nibbles: 0x9 (run 2, code 1), then 0x0,0x0,0x0,0x2 (fill, code 2) ; line 1: 0x0,0x0,0x0,0x3.
        let mut d = vec![0u8; 4];
        let top = d.len();
        d.extend_from_slice(&[0x90, 0x00, 0x20]); // 9 0 0 0 2 + pad nibble
        let bottom = d.len();
        d.extend_from_slice(&[0x00, 0x03]);
        let ctl = d.len();
        d.extend_from_slice(&[0, 0, (ctl >> 8) as u8, ctl as u8]);
        d.extend_from_slice(&[0x00, 0x03, 0x21, 0x43, 0x04, 0xff, 0xf0]);
        d.extend_from_slice(&[0x05, 0x00, 0xA0, 0x0D, 0x01, 0x40, 0x15]); // x 10-13, y 20-21
        d.extend_from_slice(&[0x06, 0, top as u8, 0, bottom as u8, 0xff]);
        let n = d.len();
        d[0] = (n >> 8) as u8;
        d[1] = n as u8;
        d[2] = (ctl >> 8) as u8;
        d[3] = ctl as u8;
        let s = decode_spu(7, &d).unwrap();
        assert_eq!((s.x, s.y, s.w, s.h), (10, 20, 4, 2));
        assert_eq!(s.pixels, vec![1, 1, 2, 2, 3, 3, 3, 3]);
        assert_eq!(s.color, [3, 4, 1, 2]);
        assert_eq!(s.alpha, [0, 15, 15, 15]);
        assert!(s.forced);
    }

    #[test]
    fn color_set_words() {
        assert_eq!(color_set(0x1234_5678), ([4, 3, 2, 1], [8, 7, 6, 5]));
    }

    #[test]
    fn ycrcb_white_and_black() {
        assert_eq!(ycrcb_rgb([235, 128, 128]), [255, 255, 255]);
        assert_eq!(ycrcb_rgb([16, 128, 128]), [0, 0, 0]);
    }
}
