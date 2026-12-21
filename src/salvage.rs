//! What can be saved from a partial DVD image MakeMKV cannot open. (owner: capture worker)
//!
//! A worn disc read only in part (ddrescue stopped for diminishing returns) can leave an image MakeMKV refuses
//! ("Failed to open disc"), although most of the film is there. The title sets' VOB files are found in the image's
//! UDF filesystem; the stretches of them the ddrescue map says were read (finished, '+') are fed in order to
//! `ffmpeg -c copy`, one MKV per unbroken stretch of at least SALVAGE_MIN_BYTES. Each part's length is measured,
//! and the rip says how much of its title it holds, so filing holds the disc (`partial_recovery`) for a person.
//! A CSS-scrambled image cannot be saved this way (ffmpeg cannot descramble): the salvage refuses.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use anyhow::{Context, anyhow, bail};
use regex::Regex;
use serde_json::{Value, json};

use crate::ddrescue::{self, SECTOR};
use crate::{media, udf, util};

/// Unbroken readable stretches shorter than this (about 4 s of DVD video) are not saved.
pub const SALVAGE_MIN_BYTES: u64 = 8 << 20;
const CHUNK: usize = 1 << 20;

/// The title sets' VOB files (VTS_nn_1.VOB ...; not the menus' VTS_nn_0.VOB) as title set -> [(path, size)] in
/// play order, from the image's file list.
pub fn title_set_vobs(files: &[(String, i64)]) -> BTreeMap<u32, Vec<(String, u64)>> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^/VIDEO_TS/VTS_(\d\d)_([1-9])\.VOB$").unwrap());
    let mut sets: BTreeMap<u32, Vec<(u32, String, u64)>> = BTreeMap::new();
    for (p, size) in files {
        if let Some(c) = RE.captures(p)
            && *size > 0
        {
            sets.entry(c[1].parse().unwrap_or(0)).or_default().push((c[2].parse().unwrap_or(0), p.clone(), *size as u64));
        }
    }
    sets.into_iter()
        .map(|(k, mut v)| {
            v.sort();
            (k, v.into_iter().map(|(_, p, s)| (p, s)).collect())
        })
        .collect()
}

/// The title set of each title, from VIDEO_TS.IFO's title search pointer table (TT_SRPT): title number (1-based)
/// -> title set number. Empty when the table is not there.
pub fn title_sets(vmg_ifo: &[u8]) -> BTreeMap<u32, u32> {
    let be32 = |o: usize| vmg_ifo.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize);
    let mut out = BTreeMap::new();
    if vmg_ifo.get(..12) != Some(b"DVDVIDEO-VMG".as_slice()) {
        return out;
    }
    let Some(at) = be32(0xC4).map(|s| s * SECTOR as usize).filter(|&a| a > 0) else { return out };
    let Some(n) = vmg_ifo.get(at..at + 2).map(|b| u16::from_be_bytes([b[0], b[1]]) as usize) else { return out };
    for i in 0..n {
        match vmg_ifo.get(at + 8 + 12 * i + 6) {
            Some(&vts) => out.insert(i as u32 + 1, vts as u32),
            None => break,
        };
    }
    out
}

/// The title set of each title (title number -> title set) from the VIDEO_TS.IFO of `img`: a DVD image file
/// (disc.iso) or a folder holding VIDEO_TS/ (a backup). Empty when it cannot be read.
pub fn image_title_sets(img: &Path) -> BTreeMap<u32, u32> {
    let vmg = if img.is_dir() {
        fs::read(img.join("VIDEO_TS/VIDEO_TS.IFO")).ok()
    } else {
        udf::Image::open(img).and_then(|i| i.read("/VIDEO_TS/VIDEO_TS.IFO", 1 << 20)).ok()
    };
    vmg.map(|b| title_sets(&b)).unwrap_or_default()
}

/// Title table entries (ops::ifo_titles) with each title's `vts` filled in from `sets` where lsdvd left it out
/// (lsdvd 0.20 prints only `vts_id`, not the number).
pub fn fill_title_sets(titles: &mut [Value], sets: &BTreeMap<u32, u32>) {
    for t in titles {
        if t["vts"].as_u64().is_none()
            && let Some(v) = t["dvd_title"].as_u64().and_then(|n| sets.get(&(n as u32)))
        {
            t["vts"] = json!(v);
        }
    }
}

/// A stretch of a title set's video that was read without a gap: where it starts in the title set's VOB data,
/// and the image's byte ranges (position, size) that hold it, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub stream_offset: u64,
    pub ranges: Vec<(u64, u64)>,
}

impl Segment {
    pub fn bytes(&self) -> u64 {
        self.ranges.iter().map(|r| r.1).sum()
    }
}

/// The unbroken readable stretches of a stream lying on the disc at `extents` (byte position, size, in stream
/// order), given the map's `finished` areas (sorted, merged): each at least `min_bytes`.
pub fn readable_segments(extents: &[(u64, u64)], finished: &[(u64, u64)], min_bytes: u64) -> Vec<Segment> {
    let mut out: Vec<Segment> = Vec::new();
    let mut cur: Option<Segment> = None;
    let mut stream = 0u64;
    let flush = |cur: &mut Option<Segment>, out: &mut Vec<Segment>| {
        if let Some(s) = cur.take().filter(|s| s.bytes() >= min_bytes) {
            out.push(s);
        }
    };
    for &(start, len) in extents {
        let end = start + len;
        let mut pos = start;
        // the finished areas overlapping [start, end), in order
        let first = finished.partition_point(|&(p, l)| p + l <= start);
        for &(p, l) in finished[first..].iter().take_while(|&&(p, _)| p < end) {
            let (a, b) = (p.max(start), (p + l).min(end));
            if a > pos {
                flush(&mut cur, &mut out); // a gap in this extent
            }
            let at = stream + (a - start);
            let seg = cur.get_or_insert_with(|| Segment { stream_offset: at, ranges: Vec::new() });
            match seg.ranges.last_mut() {
                Some(last) if last.0 + last.1 == a => last.1 += b - a,
                _ => seg.ranges.push((a, b - a)),
            }
            pos = b;
        }
        if pos < end {
            flush(&mut cur, &mut out); // the extent ends unread
        }
        stream += len;
    }
    flush(&mut cur, &mut out);
    out
}

/// A sector CSS scrambled: an MPEG pack carrying video, MPEG audio or private stream 1 whose PES header has the
/// scrambling bits set (where libdvdcss looks, byte 0x14).
pub fn scrambled(sector: &[u8]) -> bool {
    sector.len() >= 0x15
        && sector[..4] == [0, 0, 1, 0xBA]
        && sector[0x0E..0x11] == [0, 0, 1]
        && matches!(sector[0x11], 0xBD | 0xC0..=0xEF)
        && sector[0x14] & 0x30 != 0
}

/// The readable stretches of each title set of a DVD capture folder (disc.iso, disc.map): title set -> segments.
pub fn plan(capture_dir: &Path) -> anyhow::Result<BTreeMap<u32, Vec<Segment>>> {
    let map = fs::read_to_string(capture_dir.join("disc.map")).context("disc.map")?;
    let finished = ddrescue::finished_ranges(&map)?;
    let img = udf::Image::open(&capture_dir.join("disc.iso"))?;
    let sets = title_set_vobs(&img.walk()?);
    if sets.is_empty() {
        bail!("no title set VOB files (VIDEO_TS/VTS_nn_m.VOB) in the image");
    }
    let mut out = BTreeMap::new();
    for (vts, vobs) in sets {
        let mut extents = Vec::new();
        for (p, size) in &vobs {
            for (lba, n) in img.extents(p, *size)? {
                extents.push((lba * SECTOR, n * SECTOR));
            }
        }
        out.insert(vts, readable_segments(&extents, &finished, SALVAGE_MIN_BYTES));
    }
    Ok(out)
}

/// Bytes a salvage writes (every segment, about the same in MKV).
pub fn estimate(segments: &BTreeMap<u32, Vec<Segment>>) -> u64 {
    segments.values().flatten().map(Segment::bytes).sum()
}

/// Feed one segment of `iso` to ffmpeg (-c copy) into `dst`, its messages appended to `log`. Fails on a
/// scrambled sector (the file is then removed).
fn remux(iso: &File, seg: &Segment, dst: &Path, log: &Path) -> anyhow::Result<()> {
    let logf = fs::OpenOptions::new().create(true).append(true).open(log)?;
    let mut child = Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-v", "error", "-y", "-fflags", "+genpts", "-analyzeduration", "100M", "-probesize", "100M"])
        .args(["-f", "mpeg", "-i", "pipe:0", "-map", "0:v?", "-map", "0:a?", "-c", "copy"])
        .arg(dst)
        .stdin(Stdio::piped())
        .stdout(Stdio::from(logf.try_clone()?))
        .stderr(Stdio::from(logf))
        .spawn()
        .map_err(|e| anyhow!("ffmpeg: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let mut buf = vec![0u8; CHUNK];
    let mut fed = || -> anyhow::Result<()> {
        for &(pos, len) in &seg.ranges {
            let mut off = 0u64;
            while off < len {
                let n = (len - off).min(CHUNK as u64) as usize;
                iso.read_exact_at(&mut buf[..n], pos + off).with_context(|| format!("reading the image at byte {}", pos + off))?;
                if let Some(i) = buf[..n].chunks(SECTOR as usize).position(scrambled) {
                    bail!("sector {} is CSS-scrambled: this image cannot be saved without the disc's keys", (pos + off) / SECTOR + i as u64);
                }
                stdin.write_all(&buf[..n])?;
                off += n as u64;
            }
        }
        Ok(())
    };
    let r = fed();
    drop(stdin);
    if r.is_err() {
        child.kill().ok();
    }
    let st = child.wait()?;
    if let Err(e) = r {
        fs::remove_file(dst).ok();
        return Err(e);
    }
    if !st.success() {
        bail!("ffmpeg exited {} (see {})", st.code().unwrap_or(-1), log.display());
    }
    Ok(())
}

/// Save what can be read of a partial DVD image (`capture_dir`) into `out` as MKV files. `ifo_titles`: the disc's
/// own title table (dvd_title, length_s, vts), to say which title a part belongs to and how long it is whole.
/// `min_s`: parts shorter than this (the rip's minimum title length) are deleted. Returns the rip.json `files`
/// entries (each with `salvaged`) and a summary.
pub fn salvage(capture_dir: &Path, out: &Path, ifo_titles: &[Value], segments: &BTreeMap<u32, Vec<Segment>>, min_s: u64) -> anyhow::Result<(Vec<Value>, Value)> {
    let iso = File::open(capture_dir.join("disc.iso")).context("disc.iso")?;
    let log = out.join("salvage.log");
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    for (vts, segs) in segments {
        // the title set's titles; a part is that title's only when the set holds one
        let in_set: Vec<&Value> = ifo_titles.iter().filter(|t| t["vts"].as_u64() == Some(*vts as u64)).collect();
        let longest = in_set.iter().max_by_key(|t| t["length_s"].as_i64().unwrap_or(0));
        let title = if in_set.len() == 1 { in_set[0]["dvd_title"].clone() } else { Value::Null };
        for (k, seg) in segs.iter().enumerate() {
            let dst = out.join(format!("salvaged_vts{vts:02}_{}.mkv", k + 1));
            remux(&iso, seg, &dst, &log)?;
            let secs = media::duration(&dst).unwrap_or(0.0);
            let info = json!({"vts": vts, "part": k + 1, "stream_offset": seg.stream_offset, "image_bytes": seg.bytes(),
                              "recovered_s": secs.round() as u64,
                              "title_length_s": longest.map(|t| t["length_s"].clone()).unwrap_or(Value::Null)});
            if (secs as u64) < min_s {
                fs::remove_file(&dst).ok();
                skipped.push(info);
                continue;
            }
            let bytes = dst.metadata()?.len();
            files.push(json!({"title": title, "makemkv_index": null, "rip_index": null, "file": dst.to_string_lossy(),
                              "length_s": secs.round() as u64, "bytes": bytes, "chapters": null, "salvaged": info}));
        }
    }
    let recovered: u64 = files.iter().filter_map(|f| f["length_s"].as_u64()).sum();
    Ok((files, json!({"recovered_s": recovered, "skipped": skipped, "log": log.to_string_lossy(), "finished": util::now()})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vobs_by_title_set() {
        let files: Vec<(String, i64)> = [
            ("/VIDEO_TS/VIDEO_TS.IFO", 10),
            ("/VIDEO_TS/VTS_01_0.VOB", 100),
            ("/VIDEO_TS/VTS_01_2.VOB", 50),
            ("/VIDEO_TS/VTS_01_1.VOB", 1 << 30),
            ("/VIDEO_TS/VTS_02_1.VOB", 7),
            ("/VIDEO_TS/VTS_03_1.VOB", 0),
            ("/AUDIO_TS/VTS_01_1.VOB", 5),
        ]
        .iter()
        .map(|(p, s)| (p.to_string(), *s))
        .collect();
        let s = title_set_vobs(&files);
        assert_eq!(s.keys().copied().collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(s[&1], vec![("/VIDEO_TS/VTS_01_1.VOB".to_string(), 1 << 30), ("/VIDEO_TS/VTS_01_2.VOB".to_string(), 50)]);
    }

    #[test]
    fn segments_follow_the_map() {
        // two VOB extents, the second right after the first on the disc; read: [0, 300) and [350, 1000)
        let ext = [(100, 400), (500, 400)];
        let fin = [(0, 300), (350, 650)];
        let s = readable_segments(&ext, &fin, 1);
        assert_eq!(s, vec![Segment { stream_offset: 0, ranges: vec![(100, 200)] }, Segment { stream_offset: 250, ranges: vec![(350, 550)] }]);
        assert_eq!(s[1].bytes(), 550);
        // the minimum drops the short first stretch
        assert_eq!(readable_segments(&ext, &fin, 201).len(), 1);
        // an extent elsewhere on the disc continues the stretch when both ends are read
        let s = readable_segments(&[(0, 100), (1000, 100)], &[(0, 2000)], 1);
        assert_eq!(s, vec![Segment { stream_offset: 0, ranges: vec![(0, 100), (1000, 100)] }]);
        // ... and breaks it where the next extent starts unread
        let s = readable_segments(&[(0, 100), (1000, 100)], &[(0, 100), (1050, 50)], 1);
        assert_eq!(s.iter().map(|x| x.stream_offset).collect::<Vec<_>>(), vec![0, 150]);
        assert!(readable_segments(&ext, &[], 1).is_empty());
    }

    /// LOGICAL_VOLUME_IDENTIFIER-20261220-1751: one 4.3 GB title set read up to sector 1287680, then stretches.
    #[test]
    fn partial_dvd_prefix() {
        let fin = [(0, 1_287_680 * SECTOR), (1_288_000 * SECTOR, 32 * SECTOR)];
        let ext = [(1000 * SECTOR, 2_000_000 * SECTOR)];
        let s = readable_segments(&ext, &fin, SALVAGE_MIN_BYTES);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].ranges, vec![(1000 * SECTOR, 1_286_680 * SECTOR)]);
    }

    #[test]
    fn title_table() {
        // VMG IFO: TT_SRPT at sector 1 with two titles, in title sets 1 and 3
        let mut ifo = vec![0u8; 3 * 2048];
        ifo[..12].copy_from_slice(b"DVDVIDEO-VMG");
        ifo[0xC4..0xC8].copy_from_slice(&1u32.to_be_bytes());
        ifo[2048..2050].copy_from_slice(&2u16.to_be_bytes());
        ifo[2048 + 8 + 6] = 1;
        ifo[2048 + 8 + 12 + 6] = 3;
        assert_eq!(title_sets(&ifo), BTreeMap::from([(1, 1), (2, 3)]));
        assert!(title_sets(&ifo[..100]).is_empty());
        // a backup folder: VIDEO_TS/VIDEO_TS.IFO as a plain file
        let dir = std::env::temp_dir().join(format!("dr-title-sets-{}", std::process::id()));
        fs::create_dir_all(dir.join("VIDEO_TS")).unwrap();
        fs::write(dir.join("VIDEO_TS/VIDEO_TS.IFO"), &ifo).unwrap();
        assert_eq!(image_title_sets(&dir), BTreeMap::from([(1, 1), (2, 3)]));
        fs::remove_dir_all(&dir).unwrap();
        assert!(image_title_sets(&dir).is_empty());
        ifo[0] = b'X';
        assert!(title_sets(&ifo).is_empty());
    }

    #[test]
    fn css_scrambling_bit() {
        let mut s = vec![0u8; 2048];
        s[..4].copy_from_slice(&[0, 0, 1, 0xBA]);
        s[0x0E..0x12].copy_from_slice(&[0, 0, 1, 0xE0]);
        s[0x14] = 0x81;
        assert!(!scrambled(&s));
        s[0x14] = 0x91;
        assert!(scrambled(&s));
        s[0x11] = 0xBB; // a navigation pack's system header: that byte is its rate bound
        assert!(!scrambled(&s));
        s[0x11] = 0xBD;
        assert!(scrambled(&s));
        s[3] = 0xB9;
        assert!(!scrambled(&s));
    }
}
