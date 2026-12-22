//! makemkvcon: title lists (robot output), messages, discatt.dat, mkv. (owner: capture worker)
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::Serialize;

use crate::util;

/// One title from `makemkvcon -r info`. `dvd_title`: the DVD title number; for Blu-ray the playlist number
/// (00800.mpls = 800), or 100000 + the stream number for a title that is a bare stream file (00295.m2ts = 100295).
#[derive(Debug, Clone, Serialize)]
pub struct Title {
    pub makemkv_index: u32,
    pub dvd_title: Option<u32>,
    pub length_s: u64,
    pub chapters: Option<u32>,
    pub size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist: Option<String>,
    pub makemkv_file: Option<String>,
    /// TINFO 15: the angle this entry plays (MakeMKV lists a multi-angle DVD title once per angle, in order).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub angle: Option<u32>,
}

/// The MakeMKV source argument for an image: `file:` for a folder, `iso:` for an image file.
pub fn source(src: &Path) -> String {
    if src.is_dir() { format!("file:{}", src.display()) } else { format!("iso:{}", src.display()) }
}

/// `makemkvcon -r --minlength=N info` of an image file (iso:) or a folder (file:). Err(util::Timeout) at the limit.
pub fn info(src: &Path, minlength: u32, timeout: Duration) -> anyhow::Result<String> {
    let out = util::run(
        Command::new(util::makemkvcon()).args(["-r", &format!("--minlength={minlength}"), "info", &source(src)]),
        Some(timeout),
    )?;
    Ok(util::lossy(&out.stdout))
}

/// The TINFO fields of each title: index -> (field id -> value).
pub fn tinfo(info: &str) -> BTreeMap<u32, BTreeMap<u32, String>> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^TINFO:(\d+),(\d+),\d+,"(.*)"$"#).unwrap());
    let mut t: BTreeMap<u32, BTreeMap<u32, String>> = BTreeMap::new();
    for line in info.lines() {
        if let Some(c) = RE.captures(line.trim_end_matches('\r')) {
            let (Ok(i), Ok(f)) = (c[1].parse(), c[2].parse()) else { continue };
            t.entry(i).or_default().insert(f, c[3].to_string());
        }
    }
    t
}

fn hms(s: &str) -> u64 {
    let p: Vec<u64> = s.split(':').map(|x| x.trim().parse().unwrap_or(0)).collect();
    p.iter().fold(0, |acc, x| acc * 60 + x)
}

/// A Blu-ray title's number from its source file: 00800.mpls -> 800, a bare stream 00295.m2ts -> 100295.
pub fn playlist_number(playlist: &str) -> Option<u32> {
    let (stem, ext) = playlist.split_once('.')?;
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u32 = stem.parse().ok()?;
    match ext {
        "mpls" => Some(n),
        "m2ts" => Some(100_000 + n),
        _ => None,
    }
}

/// The titles in `makemkvcon -r info` output, by MakeMKV index. Fields: 2 name, 8 chapters, 9 length,
/// 10 size, 11 bytes, 15 angle, 16 source file (Blu-ray playlist or stream), 24 DVD title, 27 output file name.
pub fn titles(info: &str) -> Vec<Title> {
    tinfo(info)
        .into_iter()
        .filter(|(_, f)| [2, 8, 9, 10, 11, 16, 24, 27].iter().any(|k| f.contains_key(k)))
        .map(|(i, f)| {
            let digits = |k: u32| f.get(&k).filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()));
            let playlist = f.get(&16).filter(|v| !v.is_empty()).cloned();
            let dvd_title = digits(24)
                .and_then(|v| v.parse().ok())
                .or_else(|| playlist.as_deref().and_then(playlist_number));
            Title {
                makemkv_index: i,
                dvd_title,
                length_s: f.get(&9).map(|v| hms(v)).unwrap_or(0),
                chapters: digits(8).and_then(|v| v.parse().ok()),
                size: f.get(&10).cloned(),
                bytes: digits(11).and_then(|v| v.parse().ok()),
                playlist,
                makemkv_file: f.get(&27).cloned(),
                angle: digits(15).and_then(|v| v.parse().ok()),
            }
        })
        .collect()
}

/// Stream files a title plays (TINFO 26, the segment map, e.g. "290" or "290,291" or "1-3"), as 00290.m2ts names.
pub fn title_streams(info: &str) -> BTreeMap<u32, Vec<String>> {
    tinfo(info)
        .into_iter()
        .filter_map(|(i, f)| {
            let map = f.get(&26)?;
            let mut v = Vec::new();
            for part in map.split(',').map(str::trim) {
                let (a, b) = part.split_once('-').unwrap_or((part, part));
                if let (Ok(a), Ok(b)) = (a.trim().parse::<u32>(), b.trim().parse::<u32>()) {
                    v.extend((a..=b.min(a + 10_000)).map(|n| format!("{n:05}.m2ts")));
                }
            }
            Some((i, v))
        })
        .collect()
}

/// Why `info` output lists no titles, when MakeMKV said why (no titles, messages, no TCOUNT line).
pub fn no_titles_error(info: &str) -> Option<String> {
    if !titles(info).is_empty() || !info.contains("MSG:") || info.lines().any(|l| l.starts_with("TCOUNT:")) {
        return None;
    }
    let msgs: Vec<String> = info.lines().filter_map(parse_msg).map(|m| m.message.chars().take(200).collect()).collect();
    Some(format!("MakeMKV read no titles: {:?}", &msgs[msgs.len().saturating_sub(3)..]))
}

/// One `MSG:code,flags,count,"message","format","param",...` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Msg {
    pub code: u32,
    pub flags: u32,
    pub message: String,
    pub format: String,
    pub params: Vec<String>,
}

/// Split a robot-mode field list: comma separated, strings in double quotes (no escapes: MakeMKV writes none).
fn fields(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted => {
                // a closing quote ends the field only before a comma or the end; otherwise it is text
                if matches!(chars.peek(), None | Some(',')) {
                    quoted = false;
                } else {
                    cur.push(c);
                }
            }
            '"' if cur.is_empty() => quoted = true,
            ',' if !quoted => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

pub fn parse_msg(line: &str) -> Option<Msg> {
    let rest = line.trim_end_matches(['\r', '\n']).strip_prefix("MSG:")?;
    let f = fields(rest);
    if f.len() < 4 {
        return None;
    }
    Some(Msg {
        code: f[0].parse().ok()?,
        flags: f[1].parse().unwrap_or(0),
        message: f[3].clone(),
        format: f.get(4).cloned().unwrap_or_default(),
        params: f.get(5..).map(<[String]>::to_vec).unwrap_or_default(),
    })
}

/// The messages in makemkvcon robot output.
pub fn msgs(out: &str) -> Vec<Msg> {
    out.lines().filter_map(parse_msg).collect()
}

/// DVD titles MakeMKV skipped for a navigation error (MSG 3015 "Title #1 (2:03:25) was skipped due to navigation
/// error"): (DVD title, length in seconds). MakeMKV will not rip them; `rip` tries ffmpeg instead (dr-7gc).
pub fn skipped_titles(out: &str) -> Vec<(u32, u64)> {
    msgs(out)
        .iter()
        .filter(|m| m.code == 3015)
        .filter_map(|m| Some((m.params.first()?.trim().parse().ok()?, m.params.get(1).map(|l| hms(l)).unwrap_or(0))))
        .collect()
}

/// Content hash failures: (stream file, byte offset in it), from MSG 5076 ("Hash check failed for file X at
/// offset N") and MSG 4004 ("The source file '/BDMV/STREAM/X' is corrupt or invalid at offset N").
pub fn bad_spots(out: &str) -> BTreeSet<(String, u64)> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:Hash check failed for file |source file '/BDMV/STREAM/)(\d+\.m2ts)'? (?:is corrupt or invalid )?at offset (\d+)").unwrap()
    });
    msgs(out)
        .iter()
        .filter(|m| m.code == 5076 || m.code == 4004)
        .filter_map(|m| RE.captures(&m.message).and_then(|c| Some((c[1].to_string(), c[2].parse().ok()?))))
        .collect()
}

/// MakeMKV indexes of titles it failed to save (MSG 5003 "Failed to save title N to file F").
pub fn failed_titles(out: &str) -> Vec<u32> {
    let s: BTreeSet<u32> =
        msgs(out).iter().filter(|m| m.code == 5003).filter_map(|m| m.params.first()?.parse().ok()).collect();
    s.into_iter().collect()
}

/// Errors MakeMKV hit writing its output, as message texts: MSG 2018 "Error '%1' occurred while writing data to
/// '%2' at offset '%3'" (e.g. "Posix error - No space left on device", or "Internal error - Operation result is
/// incorrect (178)", which MakeMKV gives for a write cut short by a full disk), and any other message naming a
/// full disk. These are failures of the destination, not of the disc: re-reading cannot fix them.
pub fn write_errors(out: &str) -> Vec<String> {
    msgs(out)
        .into_iter()
        .filter(|m| m.code == 2018 || m.format.contains("occurred while writing") || is_write_error(&m.message))
        .map(|m| m.message.chars().take(300).collect())
        .collect()
}

/// A message text (as kept in a decrypt's `errors`) that is a write error (see write_errors).
pub fn is_write_error(message: &str) -> bool {
    message.contains("occurred while writing") || message.contains("No space left on device")
}

/// Error messages worth reporting: failed saves, hash check and uncorrectable errors (message text, 300 chars).
pub fn error_messages(out: &str) -> Vec<String> {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"Failed to save|HashCheck|uncorrectable|errors? of type|Error '").unwrap());
    out.lines()
        .filter(|l| l.starts_with("MSG:") && RE.is_match(l))
        .filter_map(parse_msg)
        .map(|m| m.message.chars().take(300).collect())
        .collect()
}

/// Drives MakeMKV sees: (disc:N index, device path), from DRV lines.
pub fn parse_drives(out: &str) -> Vec<(u32, String)> {
    out.lines()
        .filter_map(|l| {
            let f = fields(l.strip_prefix("DRV:")?);
            let dev = f.get(6)?.clone();
            (!dev.is_empty()).then_some((f[0].parse().ok()?, dev))
        })
        .collect()
}

/// MakeMKV names drives disc:0, disc:1, ...; the one at `dev`.
pub fn drive_index(dev: &str) -> anyhow::Result<u32> {
    let out = util::run(
        Command::new(util::makemkvcon()).args(["-r", "--cache=1", "info", "disc:9999"]),
        Some(Duration::from_secs(180)),
    )?;
    let out = util::lossy(&out.stdout);
    let real = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| p.into());
    parse_drives(&out)
        .into_iter()
        .find(|(_, d)| real(d) == real(dev))
        .map(|(i, _)| i)
        .ok_or_else(|| anyhow::anyhow!("MakeMKV does not see a drive at {dev}: {}", util::tail(&out, 500)))
}

/// `makemkvcon -r --minlength=N mkv SRC WHICH OUT` ("all" or a title index), robot output (stdout then stderr)
/// returned with the exit code.
pub fn mkv(src: &str, which: &str, out: &Path, minlength: u32) -> anyhow::Result<(i32, String)> {
    let o = util::run(
        Command::new(util::makemkvcon()).args(["-r", &format!("--minlength={minlength}"), "mkv", src, which]).arg(out),
        None,
    )?;
    let mut text = util::lossy(&o.stdout);
    text.push_str(&util::lossy(&o.stderr));
    Ok((o.status.code().unwrap_or(-1), text))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// dr-7gc: MakeMKV's listing of MI2 (title 1, the film, skipped) and THOMAS_CROWN_AFFAIR_PANSCAN (no titles).
    #[test]
    fn skipped_titles_from_msg_3015() {
        let mi2 = include_str!("../tests/fixtures/mi2_makemkv_info.txt");
        assert_eq!(skipped_titles(mi2), vec![(1, 7405)]);
        assert!(titles(mi2).iter().all(|t| t.dvd_title != Some(1)));
        let tc = include_str!("../tests/fixtures/thomas_crown_makemkv_info.txt");
        assert_eq!(skipped_titles(tc), vec![(1, 6801)]);
        assert!(titles(tc).is_empty());
        assert!(skipped_titles(DVD_INFO).is_empty());
    }

    const BD_INFO: &str = include_str!("../tests/fixtures/bd_makemkv_info.txt");
    const BD_MSGS: &str = include_str!("../tests/fixtures/bd_decrypt_msgs.txt");
    const BD_ENOSPC: &str = include_str!("../tests/fixtures/bd_decrypt_enospc.txt");

    const DVD_INFO: &str = r#"MSG:1005,0,1,"MakeMKV v2.1.0 linux(x64-release) started","%1 started","MakeMKV v2.1.0 linux(x64-release)"
TCOUNT:2
CINFO:2,0,"The Princess Bride"
TINFO:0,2,0,"The Princess Bride"
TINFO:0,8,0,"27"
TINFO:0,9,0,"1:38:13"
TINFO:0,10,0,"5.6 GB"
TINFO:0,11,0,"6034006016"
TINFO:0,24,0,"1"
TINFO:0,27,0,"The_Princess_Bride_t00.mkv"
SINFO:0,0,1,6201,"Video"
TINFO:1,2,0,"The Princess Bride"
TINFO:1,8,0,""
TINFO:1,9,0,"0:02:31"
TINFO:1,15,0,"2"
TINFO:1,24,0,"5"
TINFO:1,27,0,"The_Princess_Bride_t01.mkv"
"#;

    #[test]
    fn dvd_titles() {
        let t = titles(DVD_INFO);
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].dvd_title, Some(1));
        assert_eq!(t[0].length_s, 98 * 60 + 13);
        assert_eq!(t[0].chapters, Some(27));
        assert_eq!(t[0].bytes, Some(6_034_006_016));
        assert_eq!(t[0].size.as_deref(), Some("5.6 GB"));
        assert_eq!(t[0].makemkv_file.as_deref(), Some("The_Princess_Bride_t00.mkv"));
        assert_eq!(t[1].chapters, None);
        assert_eq!(t[1].dvd_title, Some(5));
        assert_eq!((t[0].angle, t[1].angle), (None, Some(2)));
        let v = serde_json::to_value(&t[1]).unwrap();
        assert!(v.get("bytes").is_none() && v.get("playlist").is_none());
        assert!(no_titles_error(DVD_INFO).is_none());
    }

    #[test]
    fn bluray_titles() {
        let t = titles(BD_INFO);
        assert_eq!(t.len(), 7);
        assert_eq!(t[0].playlist.as_deref(), Some("00686.mpls"));
        assert_eq!(t[0].dvd_title, Some(686));
        assert_eq!(t[0].length_s, 48 * 60 + 15);
        assert_eq!(t[0].bytes, Some(10_326_484_992));
        assert_eq!(t[1].makemkv_file.as_deref(), Some("Mad Men Season 2_t01.mkv"));
        let bare = t.iter().find(|x| x.playlist.as_deref() == Some("00295.m2ts")).unwrap();
        assert_eq!(bare.dvd_title, Some(100_295));
        let s = title_streams(BD_INFO);
        assert_eq!(s[&1], vec!["00291.m2ts".to_string()]);
    }

    #[test]
    fn msg_fields() {
        let m = parse_msg(r#"MSG:5003,0,2,"Failed to save title 1 to file /x/Mad Men, S2_t01.mkv","Failed to save title %1 to file %2","1","/x/Mad Men, S2_t01.mkv""#).unwrap();
        assert_eq!(m.code, 5003);
        assert_eq!(m.message, "Failed to save title 1 to file /x/Mad Men, S2_t01.mkv");
        assert_eq!(m.params, vec!["1".to_string(), "/x/Mad Men, S2_t01.mkv".to_string()]);
        let m = parse_msg(r#"MSG:5011,0,0,"Operation successfully completed","Operation successfully completed""#).unwrap();
        assert!(m.params.is_empty());
        assert!(parse_msg("TINFO:0,2,0,\"x\"").is_none());
    }

    #[test]
    fn decrypt_messages() {
        let spots = bad_spots(BD_MSGS);
        assert!(spots.contains(&("00290.m2ts".to_string(), 2_534_860_800)));
        assert!(spots.iter().any(|(f, o)| f == "00290.m2ts" && *o == 2_534_799_360)); // a 4004
        assert!(spots.iter().all(|(f, _)| f.ends_with(".m2ts")));
        assert_eq!(failed_titles(BD_MSGS), vec![1, 2]);
        let e = error_messages(BD_MSGS);
        assert!(e.iter().any(|m| m.starts_with("Failed to save title 1 to file ")));
        assert!(e.iter().any(|m| m.contains("errors of type 'HashCheck Error'")));
    }

    #[test]
    fn full_disk_messages() {
        // Mad Men S2 D3 decrypted onto a disk that filled up: 14 titles failed, 5 with error 178, 9 with ENOSPC
        let w = write_errors(BD_ENOSPC);
        assert_eq!(w.len(), 14);
        assert_eq!(w.iter().filter(|m| m.contains("No space left on device")).count(), 9);
        assert_eq!(w.iter().filter(|m| m.contains("(178)")).count(), 5);
        assert_eq!(failed_titles(BD_ENOSPC), vec![4, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38]);
        assert!(bad_spots(BD_ENOSPC).is_empty());
        // hash failures are read errors, not write errors
        assert!(write_errors(BD_MSGS).is_empty());
    }

    #[test]
    fn drives() {
        let d = parse_drives(BD_INFO);
        assert_eq!(d, vec![(0, "/dev/sr0".to_string())]);
    }

    #[test]
    fn misc() {
        assert_eq!(playlist_number("00800.mpls"), Some(800));
        assert_eq!(playlist_number("00295.m2ts"), Some(100_295));
        assert_eq!(playlist_number("x.mpls"), None);
        assert_eq!(hms("1:02:03"), 3723);
        assert!(no_titles_error("MSG:5010,0,0,\"Failed to open disc\",\"Failed to open disc\"\n").is_some());
    }
}
