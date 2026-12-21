//! ffprobe, chapters, contact-sheet scans and OCR of video. (owner: ops worker)
//!
//! Frames come from ffmpeg (one process per grab, or one decode pass for an OCR sweep); every ffmpeg call gets
//! an argument list, never a shell string. OCR is RapidOCR's PaddleOCR pipeline (see `ocr`).

use crate::util::{self, lossy, refuse};
use base64::Engine as _;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub mod ocr;

/// Where one title's video comes from.
#[derive(Debug, Clone)]
pub enum Source {
    /// A DVD title in a disc image (ffmpeg's dvdvideo demuxer, CSS through libdvdcss).
    Dvd { iso: PathBuf, title: u32 },
    /// A Blu-ray playlist in a decrypted backup folder (captures before 2026-12-18).
    BdBackup { dir: PathBuf, playlist: u32 },
    /// A file: a ripped MKV, or a Blu-ray title the capture decrypted into titles/.
    File(PathBuf),
}

impl Source {
    /// ffmpeg/ffprobe input arguments, seeking to `ss` first when given (dvdvideo seeks within the title; an
    /// -ss after -i would decode from the title start).
    pub fn input_args(&self, ss: Option<f64>) -> Vec<String> {
        let seek = |v: &mut Vec<String>| {
            if let Some(t) = ss {
                v.push("-ss".into());
                v.push(format!("{t:.3}"));
            }
        };
        let mut v: Vec<String> = Vec::new();
        match self {
            Source::Dvd { iso, title } => {
                v.extend(["-f".into(), "dvdvideo".into(), "-title".into(), title.to_string()]);
                seek(&mut v);
                v.extend(["-i".into(), iso.display().to_string()]);
            }
            Source::BdBackup { dir, playlist } => {
                v.extend(["-playlist".into(), playlist.to_string()]);
                seek(&mut v);
                v.extend(["-i".into(), format!("bluray:{}", dir.display())]);
            }
            Source::File(p) => {
                seek(&mut v);
                v.extend(["-i".into(), p.display().to_string()]);
            }
        }
        v
    }

    /// Several frames can be read at once from a file; dvdvideo and libdvdcss share one key cache.
    pub fn parallel(&self) -> bool {
        matches!(self, Source::File(_))
    }
}

fn ffmpeg() -> Command {
    let mut c = Command::new("ffmpeg");
    c.args(["-hide_banner", "-v", "error"]);
    c
}

fn with_env(mut c: Command, env: &[(String, String)]) -> Command {
    for (k, v) in env {
        c.env(k, v);
    }
    c
}

fn last_line(stderr: &[u8], default: &str, n: usize) -> String {
    let s = lossy(stderr);
    let l = s.trim().lines().last().unwrap_or(default).to_string();
    crate::tmdb::head(&l, n)
}

/// ffprobe's chapters and format of a source, as JSON.
pub fn probe(input: &[String], env: &[(String, String)], timeout_s: u64) -> anyhow::Result<Value> {
    let mut c = with_env(Command::new("ffprobe"), env);
    c.args(["-v", "error", "-show_chapters", "-show_format", "-of", "json"]).args(input);
    let out = util::run(&mut c, Some(Duration::from_secs(timeout_s)))?;
    if !out.status.success() {
        anyhow::bail!("ffprobe failed: {}", util::tail(lossy(&out.stderr).trim(), 400));
    }
    Ok(serde_json::from_slice(&out.stdout)?)
}

/// ffprobe of a file with its streams too (filing).
pub fn probe_file(f: &Path) -> anyhow::Result<Value> {
    let mut c = Command::new("ffprobe");
    c.args(["-v", "error", "-show_chapters", "-show_format", "-show_streams", "-of", "json"]).arg(f);
    let out = util::run(&mut c, Some(Duration::from_secs(300)))?;
    let text = lossy(&out.stdout);
    Ok(serde_json::from_str(if text.trim().is_empty() { "{}" } else { &text })?)
}

/// A file's length in seconds (None if unknown).
pub fn duration(f: &Path) -> Option<f64> {
    let j = probe(&[f.display().to_string()], &[], 120).ok()?;
    j.pointer("/format/duration")?.as_str()?.parse::<f64>().ok().filter(|d| *d > 0.0)
}

/// One frame of a scan.
#[derive(Debug, Clone)]
pub struct Frame {
    pub time_s: f64,
    pub file: Option<PathBuf>,
    pub error: Option<String>,
    pub text: Option<String>,
    /// Mean brightness 0-255 and the share of pixels brighter than BLACK_LEVEL (of the region grabbed).
    pub light: Option<(f64, f64)>,
}

/// A pixel at or below this (0-255) counts as black.
const BLACK_LEVEL: u8 = 40;
/// A frame with fewer lit pixels than this share is black: a fade, not a dark card (white text on black lights
/// a few per cent of the frame).
const BLACK_SHARE: f64 = 0.002;

/// Mean brightness and lit share of a grabbed frame.
fn light(p: &Path) -> Option<(f64, f64)> {
    let img = image::open(p).ok()?.to_luma8();
    let n = img.as_raw().len();
    if n == 0 {
        return None;
    }
    let sum: u64 = img.as_raw().iter().map(|&v| v as u64).sum();
    let lit = img.as_raw().iter().filter(|&&v| v > BLACK_LEVEL).count();
    Some((sum as f64 / n as f64, lit as f64 / n as f64))
}

impl Frame {
    pub fn to_json(&self) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("time_s".into(), json!(self.time_s));
        if let Some(e) = &self.error {
            m.insert("error".into(), json!(e));
        }
        if let Some(t) = &self.text {
            m.insert("text".into(), json!(t));
        }
        if let Some((mean, lit)) = self.light {
            m.insert("brightness".into(), json!(round(mean, 1)));
            m.insert("black".into(), json!(lit < BLACK_SHARE));
        }
        Value::Object(m)
    }
}

/// What a scan asks for.
#[derive(Debug, Clone)]
pub struct ScanSpec {
    pub times: Vec<f64>,
    pub width: u32,
    /// [x, y, w, h] as fractions of the frame.
    pub crop: Option<[f64; 4]>,
    /// Burn in this subtitle track (files only).
    pub subtitle_track: Option<u32>,
    pub ocr: bool,
}

const FONT: &str = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf";

fn grab(src: &Source, env: &[(String, String)], spec: &ScanSpec, work: &Path, i: usize, t: f64) -> Frame {
    let out = work.join(format!("f{i:03}.png"));
    let mut chain = Vec::new();
    if let Some([x, y, w, h]) = spec.crop {
        chain.push(format!("crop=iw*{w:.4}:ih*{h:.4}:iw*{x:.4}:ih*{y:.4}"));
    }
    chain.push(format!("scale={}:-2", spec.width));
    let vf = chain.join(",");
    let mut c = with_env(ffmpeg(), env);
    c.args(src.input_args(Some(t)));
    match (spec.subtitle_track, src) {
        (Some(st), Source::File(_)) => {
            c.args(["-filter_complex", &format!("[0:v][0:s:{st}]overlay[v];[v]{vf}[o]"), "-map", "[o]"]);
        }
        _ => {
            c.args(["-vf", &vf]);
        }
    }
    c.args(["-frames:v", "1", "-update", "1", "-y"]).arg(&out);
    let res = util::run(&mut c, Some(Duration::from_secs(240)));
    if !out.exists() {
        let err = match res {
            Ok(o) => last_line(&o.stderr, "no frame (past the end?)", 200),
            Err(e) => crate::tmdb::head(&e.to_string(), 200),
        };
        return Frame { time_s: t, file: None, error: Some(err), text: None, light: None };
    }
    let light = light(&out);
    Frame { time_s: t, file: Some(out), error: None, text: None, light }
}

/// The time drawn on a frame: 1m05s, or 1m05.5s for a time between whole seconds (frames half a second apart must
/// not carry the same stamp). Letters, digits and a dot: nothing to escape in drawtext.
fn stamp(t: f64) -> String {
    let tenths = (t * 10.0).round() as i64;
    let (m, s, d) = (tenths / 600, tenths / 10 % 60, tenths % 10);
    if d == 0 { format!("{m}m{s:02}s") } else { format!("{m}m{s:02}.{d}s") }
}

/// Stamp each frame with its time and tile them, 4 across (fewer if there are fewer); base64 JPEG.
fn sheet(frames: &[Frame], width: u32, work: &Path) -> anyhow::Result<Option<String>> {
    let ok: Vec<&Frame> = frames.iter().filter(|f| f.file.is_some()).collect();
    if ok.is_empty() {
        return Ok(None);
    }
    let cols = ok.len().min(4);
    let rows = ok.len().div_ceil(cols);
    let size = (width / 16).max(12);
    for (n, f) in ok.iter().enumerate() {
        let draw = format!(
            "drawtext=fontfile={FONT}:text={}:x=4:y=4:fontsize={size}:fontcolor=white:box=1:boxcolor=black@0.6:boxborderw=3",
            stamp(f.time_s)
        );
        let mut c = ffmpeg();
        c.arg("-i").arg(f.file.as_ref().unwrap()).args(["-vf", &draw, "-y"]).arg(work.join(format!("s{n:03}.png")));
        let o = util::run(&mut c, Some(Duration::from_secs(60)))?;
        if !o.status.success() {
            anyhow::bail!("ffmpeg drawtext failed: {}", util::tail(lossy(&o.stderr).trim(), 300));
        }
    }
    // Frames from one source share a size; tile pads the grid with black.
    let out = work.join("sheet.jpg");
    let mut c = ffmpeg();
    c.args(["-framerate", "1", "-i"])
        .arg(work.join("s%03d.png"))
        .args(["-vf", &format!("tile={cols}x{rows}:padding=4:color=black"), "-frames:v", "1", "-q:v", "3", "-y"])
        .arg(&out);
    let o = util::run(&mut c, Some(Duration::from_secs(120)))?;
    if !o.status.success() {
        anyhow::bail!("ffmpeg tile failed: {}", util::tail(lossy(&o.stderr).trim(), 300));
    }
    Ok(Some(base64::engine::general_purpose::STANDARD.encode(std::fs::read(&out)?)))
}

/// Grab the frames, OCR them if asked, tile them: {"sheet_jpeg_b64", "frames": [{time_s, error?|text?}]}.
pub fn scan(src: &Source, env: &[(String, String)], spec: &ScanSpec) -> anyhow::Result<Value> {
    let work = tempfile::tempdir()?;
    let workers = if src.parallel() { 4 } else { 1 };
    let mut frames: Vec<Option<Frame>> = vec![None; spec.times.len()];
    let next = std::sync::atomic::AtomicUsize::new(0);
    let slots = std::sync::Mutex::new(&mut frames);
    std::thread::scope(|sc| {
        for _ in 0..workers {
            sc.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if i >= spec.times.len() {
                        break;
                    }
                    let f = grab(src, env, spec, work.path(), i, spec.times[i]);
                    slots.lock().unwrap()[i] = Some(f);
                }
            });
        }
    });
    let mut frames: Vec<Frame> = frames.into_iter().flatten().collect();
    if spec.ocr {
        let engine = ocr_engine()?;
        for f in frames.iter_mut() {
            if let Some(p) = &f.file {
                f.text = Some(ocr_file(engine, p, 960).map(|l| l.join(" | ")).unwrap_or_default());
            }
        }
    }
    let b64 = sheet(&frames, spec.width, work.path())?;
    Ok(json!({"sheet_jpeg_b64": b64, "frames": frames.iter().map(Frame::to_json).collect::<Vec<_>>()}))
}

// ---------------------------------------------------------------- speech

/// The longest stretch `speech` transcribes in one call, seconds.
pub const SPEECH_MAX_S: f64 = 600.0;

/// Transcribe the speech from `start` to `end` (seconds into the source) with whisper.cpp:
/// {"language", "segments": [{start_s, end_s, text}], "seconds"}. `language` is a whisper code or "auto".
pub fn speech(src: &Source, env: &[(String, String)], start: f64, end: f64, language: &str) -> anyhow::Result<Value> {
    let paths = &crate::config::get().paths;
    if !paths.whisper_model.is_file() {
        return refuse(format!(
            "speech-to-text is not installed here: no whisper model at {} (paths.whisper_model, env DR_WHISPER_MODEL)",
            paths.whisper_model.display()
        ));
    }
    let t0 = Instant::now();
    let work = tempfile::tempdir()?;
    let wav = work.path().join("speech.wav");
    let mut c = with_env(ffmpeg(), env);
    c.args(src.input_args(Some(start)))
        .args(["-t", &format!("{:.3}", end - start), "-map", "0:a:0", "-vn", "-ac", "1", "-ar", "16000", "-c:a", "pcm_s16le", "-y"])
        .arg(&wav);
    let o = util::run(&mut c, Some(Duration::from_secs(300)))?;
    if !wav.is_file() || std::fs::metadata(&wav).map(|m| m.len()).unwrap_or(0) <= 44 {
        return refuse(format!("no audio from {start}-{end} s: {}", last_line(&o.stderr, "ffmpeg wrote nothing (past the end, or no audio track?)", 200)));
    }
    let base = work.path().join("speech");
    let mut w = Command::new(&paths.whisper_cli);
    w.arg("-m").arg(&paths.whisper_model).arg("-f").arg(&wav).args(["-l", language, "-oj", "-np", "-t", "4", "-of"]).arg(&base);
    let o = match util::run(&mut w, Some(Duration::from_secs(900))) {
        Ok(o) => o,
        Err(e) => return refuse(format!("speech-to-text is not installed here: {e} (paths.whisper_cli, env DR_WHISPER_CLI)")),
    };
    let json_path = base.with_extension("json");
    if !o.status.success() || !json_path.is_file() {
        anyhow::bail!("whisper-cli failed: {}", util::tail(lossy(&o.stderr).trim(), 400));
    }
    let j: Value = serde_json::from_str(&lossy(&std::fs::read(&json_path)?))?;
    Ok(json!({
        "language": j.pointer("/result/language").cloned().unwrap_or(Value::Null),
        "segments": whisper_segments(&j, start),
        "seconds": round(t0.elapsed().as_secs_f64(), 1),
    }))
}

/// whisper-cli's JSON (`transcription`: [{offsets: {from, to} in ms, text}]) as segments timed in the source,
/// `offset` seconds being where the audio began. Empty segments are dropped; bracketed non-speech ones ("[Music]")
/// are kept: a song is evidence too.
pub fn whisper_segments(j: &Value, offset: f64) -> Vec<Value> {
    let ms = |x: &Value, k: &str| x.pointer(&format!("/offsets/{k}")).and_then(Value::as_f64).unwrap_or(0.0) / 1000.0;
    j.get("transcription")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|x| {
            let text = x.get("text").and_then(Value::as_str).unwrap_or("").trim();
            (!text.is_empty()).then(|| {
                json!({"start_s": round(offset + ms(x, "from"), 2), "end_s": round(offset + ms(x, "to"), 2), "text": text})
            })
        })
        .collect()
}

// ---------------------------------------------------------------- OCR

/// The OCR engine (RapidOCR's models and processing, see `ocr`).
pub fn ocr_engine() -> anyhow::Result<&'static ocr::Ocr> {
    ocr::engine()
}

/// A line is reported when RapidOCR scores it this high (the Python tools' cut-off).
pub const OCR_MIN_SCORE: f32 = 0.6;

/// The lines read in an image file, detected at up to `limit_side_len` px (960 for scan frames, 480 for a
/// sweep, as the Python tools set RapidOCR), with score OCR_MIN_SCORE or more.
pub fn ocr_file(engine: &ocr::Ocr, p: &Path, limit_side_len: usize) -> anyhow::Result<Vec<String>> {
    let mut t = Instant::now();
    let rgb = image::open(p)?.into_rgb8();
    ocr::prof::lap(0, &mut t);
    let scored = engine.read_scored(&rgb, limit_side_len)?;
    if std::env::var_os("DR_OCR_DEBUG").is_some() {
        eprintln!("ocr {}: {scored:?}", p.display()); // every line read, with its score
    }
    Ok(scored.into_iter().filter(|(_, s)| *s >= OCR_MIN_SCORE).map(|(t, _)| t).collect())
}

/// Read the text on screen over [start, end) s of a source, one frame every `step` s at `width` px, decoded in
/// one pass and every frame read: {"lines": [{time_s, text}], "frames", "ocr_calls", "seconds"} or {"error"}.
/// A line is listed when its text differs from the last text read. Frames are read while ffmpeg is still decoding
/// the next ones: frame k is complete once frame k + 1 exists or ffmpeg has exited.
pub fn ocr_sweep(src: &Source, env: &[(String, String)], start: f64, end: f64, step: f64, width: u32) -> anyhow::Result<Value> {
    let t0 = Instant::now();
    let work = tempfile::tempdir()?;
    let mut c = with_env(ffmpeg(), env);
    c.args(src.input_args(Some(start)))
        .args(["-t", &format!("{:.3}", end - start), "-vf", &format!("fps={},scale={width}:-2", 1.0 / step), "-y"])
        .arg(work.path().join("f%05d.png"));
    let frame = |k: usize| work.path().join(format!("f{:05}.png", k + 1));
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => return Ok(json!({"error": crate::tmdb::head(&format!("{:?}: {e}", c.get_program()), 300)})),
    };
    let mut err = child.stderr.take().unwrap();
    let stderr = std::thread::spawn(move || {
        let mut b = Vec::new();
        std::io::Read::read_to_end(&mut err, &mut b).ok();
        b
    });
    let limit = Duration::from_secs(900);
    let (mut running, mut timed_out, mut ffmpeg_s, mut waiting) = (true, false, 0.0, Duration::ZERO);
    let mut engine: Option<ocr::Lease> = None;
    let mut lines = Vec::new();
    let mut last: Option<String> = None;
    let mut k = 0;
    loop {
        if running {
            if child.try_wait()?.is_some() {
                running = false;
            } else if t0.elapsed() > limit {
                child.kill().ok();
                child.wait().ok();
                (running, timed_out) = (false, true);
            }
            if !running {
                ffmpeg_s = t0.elapsed().as_secs_f64();
            }
        }
        if frame(k).exists() && (!running || frame(k + 1).exists()) {
            let engine = match &engine {
                Some(e) => e,
                None => engine.insert(ocr::lease()?),
            };
            let txt = ocr_file(engine, &frame(k), 480).map(|l| l.join(" | ")).unwrap_or_default().trim().to_string();
            if !txt.is_empty() && Some(&txt) != last.as_ref() {
                lines.push(json!({"time_s": round(start + (k as f64 + 0.5) * step, 2), "text": txt}));
            }
            if !txt.is_empty() {
                last = Some(txt);
            }
            k += 1;
        } else if running {
            let t = Instant::now();
            std::thread::sleep(Duration::from_millis(10));
            waiting += t.elapsed();
        } else {
            break;
        }
    }
    let stderr = stderr.join().unwrap_or_default();
    if k == 0 {
        let err = if timed_out { format!("{:?} still running after {} s", c.get_program(), limit.as_secs()) } else { last_line(&stderr, "no frames", 300) };
        return Ok(json!({"error": crate::tmdb::head(&err, 300)}));
    }
    if ocr::prof::on() {
        let w = round(waiting.as_secs_f64(), 2);
        eprintln!("ocr profile: {}", json!({"ffmpeg_s": round(ffmpeg_s, 2), "waiting_s": w, "ms_per_frame": ocr::prof::take()}));
    }
    Ok(json!({"lines": lines, "frames": k, "ocr_calls": k, "seconds": round(t0.elapsed().as_secs_f64(), 1)}))
}

/// Round to `d` decimals.
pub fn round(x: f64, d: i32) -> f64 {
    let m = 10f64.powi(d);
    (x * m).round() / m
}

/// Refuse a crop that is not [x, y, w, h] inside the frame.
pub fn check_crop(v: &Value) -> anyhow::Result<Option<[f64; 4]>> {
    const MSG: &str = "crop is [x, y, width, height] as fractions of the frame, inside 0-1";
    if v.is_null() {
        return Ok(None);
    }
    let Some(a) = v.as_array() else { return refuse(MSG) };
    let f: Vec<f64> = a.iter().filter_map(num).collect();
    if f.len() != 4 || a.len() != 4 {
        return refuse(MSG);
    }
    let (x, y, w, h) = (f[0], f[1], f[2], f[3]);
    if !((0.0..1.0).contains(&x) && (0.0..1.0).contains(&y) && 0.0 < w && w <= 1.0 - x + 1e-9 && 0.0 < h && h <= 1.0 - y + 1e-9) {
        return refuse(MSG);
    }
    Ok(Some([x, y, w, h]))
}

/// A number given as a JSON number or a numeric string.
pub fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_shows_tenths_only_between_seconds() {
        assert_eq!(stamp(43.0), "0m43s");
        assert_eq!(stamp(43.5), "0m43.5s");
        assert_eq!(stamp(65.04), "1m05s");
        assert_eq!(stamp(599.96), "10m00s");
    }

    #[test]
    fn light_tells_a_fade_from_a_dark_card() {
        let dir = tempfile::tempdir().unwrap();
        let black = dir.path().join("black.png");
        image::GrayImage::from_pixel(100, 50, image::Luma([8])).save(&black).unwrap();
        let mut card = image::GrayImage::from_pixel(100, 50, image::Luma([8]));
        for x in 40..60 {
            for y in 20..25 {
                card.put_pixel(x, y, image::Luma([230]));
            }
        }
        let card_p = dir.path().join("card.png");
        card.save(&card_p).unwrap();
        let f = |p: &Path| Frame { time_s: 1.0, file: Some(p.into()), error: None, text: None, light: light(p) }.to_json();
        assert_eq!(f(&black)["black"], json!(true));
        assert_eq!(f(&black)["brightness"], json!(8.0));
        assert_eq!(f(&card_p)["black"], json!(false));
    }

    #[test]
    fn whisper_segments_are_timed_in_the_title() {
        let j = json!({"result": {"language": "en"}, "transcription": [
            {"offsets": {"from": 0, "to": 2500}, "text": " Craig, you made the finals!"},
            {"offsets": {"from": 2500, "to": 4000}, "text": "  "},
            {"offsets": {"from": 4000, "to": 9000}, "text": " [Music]"}
        ]});
        let segs = whisper_segments(&j, 560.0);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0], json!({"start_s": 560.0, "end_s": 562.5, "text": "Craig, you made the finals!"}));
        assert_eq!(segs[1]["start_s"], json!(564.0));
    }
}
