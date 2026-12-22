//! Running ddrescue with stop rules, and reading its map. (owner: capture worker)

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::util;

pub const SECTOR: u64 = 2048;
/// How often the map is looked at while ddrescue runs.
const CHECK_EVERY: Duration = Duration::from_secs(30);

/// Bytes per map status: '+' finished, '-' bad sector, '*' non-trimmed, '/' non-scraped, '?' untried.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ByStatus {
    #[serde(rename = "+")]
    pub finished: u64,
    #[serde(rename = "-")]
    pub bad: u64,
    #[serde(rename = "*")]
    pub non_trimmed: u64,
    #[serde(rename = "/")]
    pub non_scraped: u64,
    #[serde(rename = "?")]
    pub untried: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BadArea {
    pub start_sector: u64,
    pub sectors: u64,
    pub status: String,
}

/// Totals from a ddrescue map (the shape summary.json keeps under `map`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MapStats {
    pub rescued_bytes: u64,
    pub unread_bytes: u64,
    pub by_status: ByStatus,
    pub bad_areas: usize,
    /// The first 500 areas that are not finished.
    pub bad_area_list: Vec<BadArea>,
}

impl MapStats {
    /// The same without `bad_area_list` (for pass1.json).
    pub fn brief(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        if let Some(o) = v.as_object_mut() {
            o.remove("bad_area_list");
        }
        v
    }
}

fn data_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
}

fn hex(s: &str) -> Option<u64> {
    u64::from_str_radix(s.trim_start_matches("0x").trim_start_matches("0X"), 16).ok()
}

/// The map's status line: (current_status, current_pass), ("?", 1) when there is none.
pub fn parse_position(text: &str) -> (String, u32) {
    match data_lines(text).next() {
        Some(l) => {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.get(1).unwrap_or(&"?").to_string(), f.get(2).and_then(|p| p.parse().ok()).unwrap_or(1))
        }
        None => ("?".into(), 1),
    }
}

/// Totals from the text of a ddrescue map.
pub fn parse_map(text: &str) -> anyhow::Result<MapStats> {
    let mut s = MapStats::default();
    let mut bad = Vec::new();
    for line in data_lines(text).skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        let (Some(pos), Some(size), Some(st)) = (f.first().and_then(|x| hex(x)), f.get(1).and_then(|x| hex(x)), f.get(2))
        else {
            anyhow::bail!("bad map line {line:?}");
        };
        let slot = match *st {
            "+" => &mut s.by_status.finished,
            "-" => &mut s.by_status.bad,
            "*" => &mut s.by_status.non_trimmed,
            "/" => &mut s.by_status.non_scraped,
            "?" => &mut s.by_status.untried,
            _ => anyhow::bail!("bad map status in {line:?}"),
        };
        *slot += size;
        if *st != "+" {
            bad.push(BadArea { start_sector: pos / SECTOR, sectors: size / SECTOR, status: st.to_string() });
        }
    }
    let b = &s.by_status;
    s.rescued_bytes = b.finished;
    s.unread_bytes = b.bad + b.non_trimmed + b.non_scraped + b.untried;
    s.bad_areas = bad.len();
    bad.truncate(500);
    s.bad_area_list = bad;
    Ok(s)
}

/// The finished ('+') areas of a ddrescue map as (byte position, size), in order, touching areas merged.
pub fn finished_ranges(text: &str) -> anyhow::Result<Vec<(u64, u64)>> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for line in data_lines(text).skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        let (Some(pos), Some(size), Some(st)) = (f.first().and_then(|x| hex(x)), f.get(1).and_then(|x| hex(x)), f.get(2))
        else {
            anyhow::bail!("bad map line {line:?}");
        };
        if *st != "+" || size == 0 {
            continue;
        }
        match out.last_mut() {
            Some(last) if last.0 + last.1 == pos => last.1 += size,
            _ => out.push((pos, size)),
        }
    }
    Ok(out)
}

/// A ddrescue map with the finished parts of `areas` (byte ranges [from, to), sorted, apart) marked untried, so the
/// next run reads them again; what is already not finished keeps its status. Also the bytes marked.
pub fn mark_untried(text: &str, areas: &[(u64, u64)]) -> anyhow::Result<(String, u64)> {
    let mut blocks: Vec<(u64, u64, String)> = Vec::new(); // (from, to, status)
    let mut push = |a: u64, b: u64, st: &str| match blocks.last_mut() {
        _ if a >= b => {}
        Some(last) if last.1 == a && last.2 == st => last.1 = b,
        _ => blocks.push((a, b, st.to_string())),
    };
    let mut marked = 0;
    for line in data_lines(text).skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        let (Some(pos), Some(size), Some(st)) = (f.first().and_then(|x| hex(x)), f.get(1).and_then(|x| hex(x)), f.get(2))
        else {
            anyhow::bail!("bad map line {line:?}");
        };
        let end = pos + size;
        if *st != "+" {
            push(pos, end, st);
            continue;
        }
        let mut at = pos;
        for &(a, b) in areas {
            let (a, b) = (a.clamp(at, end), b.clamp(at, end));
            if a < b {
                push(at, a, "+");
                push(a, b, "?");
                marked += b - a;
                at = b;
            }
        }
        push(at, end, "+");
    }
    let mut out: String = text.lines().take_while(|l| l.starts_with('#')).filter(|l| !l.contains("current_pos")).map(|l| format!("{l}\n")).collect();
    out += "# current_pos  current_status  current_pass\n0x00000000     ?               1\n#      pos        size  status\n";
    for (a, b, st) in blocks {
        out += &format!("0x{a:08X}  0x{:08X}  {st}\n", b - a);
    }
    Ok((out, marked))
}

pub fn map_stats(mapf: &Path) -> anyhow::Result<MapStats> {
    parse_map(&std::fs::read_to_string(mapf)?)
}

/// When to stop a ddrescue run early. ddrescue writes its map on SIGTERM, so a stopped run is consistent
/// and can be continued.
#[derive(Debug, Clone)]
pub struct StopRules {
    /// Total run time.
    pub timeout: Option<Duration>,
    /// No change to the map for this long: the drive has hung.
    pub stall: Duration,
    /// (window, min_bytes): stop when the last `window` rescued less than `min_bytes`.
    pub diminish: Option<(Duration, u64)>,
    /// Apply `diminish` only once the first sweep is over (the map's status line has left "? pass 1").
    pub after_first_sweep: bool,
}

/// ddrescue's exit code, or why it was stopped ("timeout", "stalled", "diminishing").
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Exit {
    Code(i32),
    Stopped(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct RunResult {
    pub args: Vec<String>,
    pub exit: Exit,
    pub seconds: u64,
}

impl RunResult {
    pub fn stopped_for(&self, why: &str) -> bool {
        self.exit == Exit::Stopped(why.into())
    }
}

/// The decision of one check, from the history of (seconds since start, rescued bytes).
fn diminished(history: &[(f64, u64)], now: f64, rescued: u64, window: Duration, min_bytes: u64) -> bool {
    let cutoff = now - window.as_secs_f64();
    match history.iter().rev().find(|(t, _)| *t <= cutoff) {
        Some((_, before)) => rescued.saturating_sub(*before) < min_bytes,
        None => false,
    }
}

/// Run `ddrescue -b 2048 -d ARGS DEV ISO MAP`, its output going to `log`, until it exits or a stop rule ends it.
pub fn run(dev: &str, iso: &Path, mapf: &Path, args: &[String], log: &mut File, rules: &StopRules) -> anyhow::Result<RunResult> {
    let mut cmd = Command::new("ddrescue");
    cmd.args(["-b", &SECTOR.to_string(), "-d"]).args(args).arg(dev).arg(iso).arg(mapf);
    let shown = format!("ddrescue -b {SECTOR} -d {} {dev} {} {}", args.join(" "), iso.display(), mapf.display());
    writeln!(log, "\n== {} {shown}", util::now())?;
    log.flush()?;
    let t0 = Instant::now();
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log.try_clone()?))
        .spawn()
        .map_err(|e| anyhow::anyhow!("ddrescue: {e}"))?;
    let mut last: Option<Vec<u8>> = None;
    let mut changed = Instant::now();
    let mut history: Vec<(f64, u64)> = Vec::new();
    let mut next_check = Instant::now() + CHECK_EVERY;
    let exit = loop {
        if let Some(st) = child.try_wait()? {
            break Exit::Code(st.code().unwrap_or(-1));
        }
        std::thread::sleep(Duration::from_millis(500));
        if Instant::now() < next_check {
            continue;
        }
        next_check = Instant::now() + CHECK_EVERY;
        let text = std::fs::read(mapf).ok();
        if text != last {
            last = text.clone();
            changed = Instant::now();
        }
        let mut stop = if rules.timeout.is_some_and(|t| t0.elapsed() > t) {
            Some("timeout")
        } else if changed.elapsed() > rules.stall {
            Some("stalled")
        } else {
            None
        };
        if let (None, Some((window, min_bytes)), Some(text)) = (stop, rules.diminish, text.as_deref()) {
            let text = String::from_utf8_lossy(text);
            if let Ok(stats) = parse_map(&text) {
                let t = t0.elapsed().as_secs_f64();
                history.push((t, stats.rescued_bytes));
                let swept = !rules.after_first_sweep || parse_position(&text) != ("?".to_string(), 1);
                if swept && diminished(&history, t, stats.rescued_bytes, window, min_bytes) {
                    stop = Some("diminishing");
                }
            }
        }
        if let Some(why) = stop {
            terminate(&mut child, Duration::from_secs(120));
            writeln!(log, "\n== {} stopped: {why}", util::now())?;
            break Exit::Stopped(why.into());
        }
    };
    log.flush()?;
    Ok(RunResult { args: args.to_vec(), exit, seconds: t0.elapsed().as_secs() })
}

/// SIGTERM (ddrescue then writes its map), SIGKILL if it is still there after `grace`.
pub fn terminate(child: &mut std::process::Child, grace: Duration) {
    // SAFETY: signalling our own child process by pid.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let t = Instant::now();
    while t.elapsed() < grace {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    child.kill().ok();
    child.wait().ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    const DVD_MAP: &str = include_str!("../tests/fixtures/dvd.map");

    const DAMAGED: &str = "# Mapfile. Created by GNU ddrescue version 1.29
# current_pos  current_status  current_pass
0x10000000     *               1
#      pos        size  status
0x00000000  0x0FFFF000  +
0x0FFFF000  0x00001000  -
0x10000000  0x00010000  *
0x10010000  0x00000800  /
0x10010800  0x10000000  ?
0x20010800  0x00800000  +
";

    #[test]
    fn clean_dvd_map() {
        let s = parse_map(DVD_MAP).unwrap();
        assert_eq!(s.rescued_bytes, 7_211_563_008);
        assert_eq!(s.unread_bytes, 0);
        assert_eq!(s.bad_areas, 0);
        assert_eq!(parse_position(DVD_MAP), ("+".to_string(), 2));
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["by_status"]["+"], 7_211_563_008u64);
        assert_eq!(v["by_status"]["?"], 0);
        assert!(s.brief().get("bad_area_list").is_none());
    }

    #[test]
    fn damaged_map() {
        let s = parse_map(DAMAGED).unwrap();
        assert_eq!(s.by_status.finished, 0x0FFFF000 + 0x00800000);
        assert_eq!(s.by_status.bad, 0x1000);
        assert_eq!(s.by_status.non_trimmed, 0x10000);
        assert_eq!(s.by_status.non_scraped, 0x800);
        assert_eq!(s.by_status.untried, 0x10000000);
        assert_eq!(s.unread_bytes, 0x1000 + 0x10000 + 0x800 + 0x10000000);
        assert_eq!(s.bad_areas, 4);
        assert_eq!(s.bad_area_list[0], BadArea { start_sector: 0x0FFFF000 / 2048, sectors: 2, status: "-".into() });
        assert_eq!(s.bad_area_list[2].sectors, 1);
        assert_eq!(parse_position(DAMAGED), ("*".to_string(), 1));
    }

    #[test]
    fn finished_areas() {
        assert_eq!(finished_ranges(DAMAGED).unwrap(), vec![(0, 0x0FFFF000), (0x20010800, 0x00800000)]);
        assert_eq!(finished_ranges("0x0 + 2\n0x0 0x800 +\n0x800 0x800 +\n0x1000 0x800 ?\n").unwrap(), vec![(0, 0x1000)]);
        assert_eq!(finished_ranges(DVD_MAP).unwrap(), vec![(0, 7_211_563_008)]);
    }

    #[test]
    fn marking_untried() {
        // in the first area, across into the bad sectors, and past the end
        let (m, n) = mark_untried(DAMAGED, &[(0x1000, 0x3000), (0x0FFFE000, 0x10000800), (0x20800000, 0x30000000)]).unwrap();
        assert_eq!(n, 0x2000 + 0x1000 + 0x10800);
        let (a, b) = (parse_map(DAMAGED).unwrap(), parse_map(&m).unwrap());
        assert_eq!(b.by_status, ByStatus { finished: a.by_status.finished - n, untried: a.by_status.untried + n, ..a.by_status });
        assert_eq!(finished_ranges(&m).unwrap(), vec![(0, 0x1000), (0x3000, 0x0FFFB000), (0x20010800, 0x007EF800)]);
        assert_eq!(parse_position(&m), ("?".to_string(), 1));
        assert!(m.starts_with("# Mapfile. Created by GNU ddrescue"));
        // nothing to mark: the same areas; marking again changes nothing
        assert_eq!(mark_untried(DAMAGED, &[]).unwrap().1, 0);
        assert_eq!(mark_untried(&m, &[(0x1000, 0x3000)]).unwrap(), (m.clone(), 0));
    }

    #[test]
    fn fresh_map_position() {
        assert_eq!(parse_position("# nothing yet\n"), ("?".to_string(), 1));
        assert_eq!(parse_position("0x00000000  ?  1\n0x0 0x100 ?\n"), ("?".to_string(), 1));
        assert!(parse_map("0x0 ? 1\n0x0 zz +\n").is_err());
    }

    #[test]
    fn diminishing_window() {
        let w = Duration::from_secs(100);
        // nothing a full window old yet
        assert!(!diminished(&[(0.0, 0), (50.0, 10)], 50.0, 10, w, 1000));
        // 100 s ago: 0 bytes; now 500 < 1000
        assert!(diminished(&[(0.0, 0), (60.0, 400), (100.0, 500)], 100.0, 500, w, 1000));
        // compares with the newest entry at least a window old
        assert!(!diminished(&[(0.0, 0), (10.0, 5000), (110.0, 6100)], 110.0, 6100, w, 1000));
        assert!(diminished(&[(0.0, 0), (10.0, 5000), (110.0, 5500)], 110.0, 5500, w, 1000));
    }
}
