//! RapidOCR's PaddleOCR pipeline, in Rust: the same three models and the same pre- and post-processing as the
//! Python tools used (rapidocr 3.10.1, its default config), so the text read is the same. (owner: ops worker)
//!
//!   detection   PP-OCRv6_det_small.onnx              DB text detector: probability map -> boxes
//!   direction   ch_ppocr_mobile_v2.0_cls_mobile.onnx  0 or 180 degrees, per text line
//!   recognition PP-OCRv6_rec_small.onnx              CTC over the dictionary stored in the model's metadata
//!
//! The models run on ONNX Runtime (the `ort` crate, the runtime library loaded at start: $ORT_DYLIB_PATH, else
//! /usr/local/lib/libonnxruntime.so). They are read from $DR_OCR_MODELS, else /usr/local/share/rapidocr.
//! The image work RapidOCR does with OpenCV (resize, findContours, minAreaRect, warpPerspective) is done here,
//! following OpenCV's arithmetic (fixed-point bilinear and bicubic interpolation), and pyclipper's round offset.

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// Time spent per OCR stage, summed over every call, when $DR_OCR_PROFILE is set.
pub mod prof {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    pub const STAGES: [&str; 11] =
        ["decode", "preprocess", "det_pre", "det_infer", "det_post", "crop", "cls_pre", "cls_infer", "rec_pre", "rec_infer", "rec_decode"];
    static NS: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];
    static CALLS: AtomicU64 = AtomicU64::new(0);

    pub fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("DR_OCR_PROFILE").is_some())
    }

    /// Add the time since `t` to `stage` and restart `t`.
    #[inline]
    pub fn lap(stage: usize, t: &mut Instant) {
        if on() {
            let now = Instant::now();
            NS[stage].fetch_add((now - *t).as_nanos() as u64, Ordering::Relaxed);
            *t = now;
        }
    }

    pub fn count_call() {
        if on() {
            CALLS.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// {"calls": n, "<stage>": ms per call, ...}, and the counters reset.
    pub fn take() -> serde_json::Value {
        let n = CALLS.swap(0, Ordering::Relaxed).max(1) as f64;
        let mut m = serde_json::Map::new();
        m.insert("calls".into(), n.into());
        for (i, s) in STAGES.iter().enumerate() {
            let ms = NS[i].swap(0, Ordering::Relaxed) as f64 / 1e6 / n;
            m.insert((*s).into(), ((ms * 100.0).round() / 100.0).into());
        }
        serde_json::Value::Object(m)
    }
}

/// A BGR image, 8 bits per channel, rows top to bottom (OpenCV's layout, which the models were trained on).
#[derive(Clone)]
pub struct Img {
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>,
}

impl Img {
    pub fn from_rgb(img: &image::RgbImage) -> Img {
        let (w, h) = (img.width() as usize, img.height() as usize);
        let mut data = Vec::with_capacity(w * h * 3);
        for p in img.pixels() {
            data.extend([p[2], p[1], p[0]]);
        }
        Img { w, h, data }
    }

    #[inline]
    fn px(&self, x: usize, y: usize, c: usize) -> u8 {
        self.data[(y * self.w + x) * 3 + c]
    }

    /// Rotated 90 degrees counter-clockwise (numpy's rot90).
    fn rot90(&self) -> Img {
        let (w, h) = (self.h, self.w);
        let mut data = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                for c in 0..3 {
                    data[(y * w + x) * 3 + c] = self.px(self.w - 1 - y, x, c);
                }
            }
        }
        Img { w, h, data }
    }

    /// Rotated 180 degrees.
    fn rot180(&self) -> Img {
        let mut data = vec![0u8; self.data.len()];
        let n = self.w * self.h;
        for i in 0..n {
            data[i * 3..i * 3 + 3].copy_from_slice(&self.data[(n - 1 - i) * 3..(n - 1 - i) * 3 + 3]);
        }
        Img { w: self.w, h: self.h, data }
    }

    /// Columns [x0, x0 + w).
    fn crop_cols(&self, x0: usize, w: usize) -> Img {
        let mut data = Vec::with_capacity(w * self.h * 3);
        for y in 0..self.h {
            let s = (y * self.w + x0) * 3;
            data.extend_from_slice(&self.data[s..s + w * 3]);
        }
        Img { w, h: self.h, data }
    }
}

/// numpy/OpenCV rounding: half to even.
fn rint(x: f64) -> f64 {
    x.round_ties_even()
}

/// cv2.resize(INTER_LINEAR) of an 8-bit image, with OpenCV's 11-bit fixed-point weights.
pub fn resize_linear(src: &Img, nw: usize, nh: usize) -> Img {
    if nw == src.w && nh == src.h {
        return src.clone();
    }
    fn taps(dst: usize, srcn: usize) -> Vec<(usize, usize, i32, i32)> {
        let scale = srcn as f64 / dst as f64;
        (0..dst)
            .map(|d| {
                let mut f = ((d as f64 + 0.5) * scale - 0.5) as f32;
                let mut s = f.floor() as i64;
                f -= s as f32;
                if s < 0 {
                    f = 0.0;
                    s = 0;
                }
                if s >= srcn as i64 - 1 {
                    f = 0.0;
                    s = srcn as i64 - 1;
                }
                let a0 = rint(((1.0 - f) * 2048.0) as f64) as i32;
                let a1 = rint((f * 2048.0) as f64) as i32;
                let s = s as usize;
                (s, (s + 1).min(srcn - 1), a0, a1)
            })
            .collect()
    }
    let xt = taps(nw, src.w);
    let yt = taps(nh, src.h);
    // Horizontal pass on every source row needed, then vertical.
    let mut rows: Vec<Option<Vec<i32>>> = vec![None; src.h];
    let mut out = vec![0u8; nw * nh * 3];
    for (dy, &(y0, y1, b0, b1)) in yt.iter().enumerate() {
        for &sy in &[y0, y1] {
            if rows[sy].is_none() {
                let mut r = vec![0i32; nw * 3];
                for (dx, &(x0, x1, a0, a1)) in xt.iter().enumerate() {
                    for c in 0..3 {
                        r[dx * 3 + c] = src.px(x0, sy, c) as i32 * a0 + src.px(x1, sy, c) as i32 * a1;
                    }
                }
                rows[sy] = Some(r);
            }
        }
        let (r0, r1) = (rows[y0].as_ref().unwrap(), rows[y1].as_ref().unwrap());
        for i in 0..nw * 3 {
            let v = ((((r0[i] >> 4) * b0) >> 16) + (((r1[i] >> 4) * b1) >> 16) + 2) >> 2;
            out[dy * nw * 3 + i] = v.clamp(0, 255) as u8;
        }
    }
    Img { w: nw, h: nh, data: out }
}

// ---------------------------------------------------------------- geometry

type Pt = [f64; 2];

fn cross(o: Pt, a: Pt, b: Pt) -> f64 {
    (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0])
}

fn convex_hull(mut pts: Vec<Pt>) -> Vec<Pt> {
    pts.sort_by(|a, b| a.partial_cmp(b).unwrap());
    pts.dedup();
    if pts.len() < 3 {
        return pts;
    }
    let mut lower: Vec<Pt> = Vec::new();
    for &p in &pts {
        while lower.len() >= 2 && cross(lower[lower.len() - 2], lower[lower.len() - 1], p) <= 0.0 {
            lower.pop();
        }
        lower.push(p);
    }
    let mut upper: Vec<Pt> = Vec::new();
    for &p in pts.iter().rev() {
        while upper.len() >= 2 && cross(upper[upper.len() - 2], upper[upper.len() - 1], p) <= 0.0 {
            upper.pop();
        }
        upper.push(p);
    }
    lower.pop();
    upper.pop();
    lower.extend(upper);
    lower
}

/// cv2.minAreaRect + cv2.boxPoints: the four corners of the smallest rectangle around the points, and its
/// shorter side.
fn min_area_rect(pts: &[Pt]) -> ([Pt; 4], f64) {
    let hull = convex_hull(pts.to_vec());
    if hull.len() == 1 {
        return ([hull[0]; 4], 0.0);
    }
    if hull.len() == 2 {
        let (a, b) = (hull[0], hull[1]);
        return ([a, b, b, a], 0.0);
    }
    let mut best: Option<(f64, [Pt; 4], f64)> = None;
    for i in 0..hull.len() {
        let (p, q) = (hull[i], hull[(i + 1) % hull.len()]);
        let len = ((q[0] - p[0]).powi(2) + (q[1] - p[1]).powi(2)).sqrt();
        if len == 0.0 {
            continue;
        }
        let u = [(q[0] - p[0]) / len, (q[1] - p[1]) / len];
        let v = [-u[1], u[0]];
        let (mut a0, mut a1, mut b0, mut b1) = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
        for h in &hull {
            let a = h[0] * u[0] + h[1] * u[1];
            let b = h[0] * v[0] + h[1] * v[1];
            a0 = a0.min(a);
            a1 = a1.max(a);
            b0 = b0.min(b);
            b1 = b1.max(b);
        }
        let area = (a1 - a0) * (b1 - b0);
        if best.as_ref().is_none_or(|(ba, _, _)| area < *ba - 1e-9) {
            let c = |a: f64, b: f64| [a * u[0] + b * v[0], a * u[1] + b * v[1]];
            best = Some((area, [c(a0, b0), c(a1, b0), c(a1, b1), c(a0, b1)], (a1 - a0).min(b1 - b0)));
        }
    }
    let (_, corners, side) = best.unwrap();
    (corners, side)
}

/// RapidOCR's get_mini_boxes: the min-area rectangle as [top-left, top-right, bottom-right, bottom-left].
fn mini_box(pts: &[Pt]) -> ([Pt; 4], f64) {
    let (c, side) = min_area_rect(pts);
    let mut p = c.to_vec();
    p.sort_by(|a, b| a[0].partial_cmp(&b[0]).unwrap());
    let (i1, i4) = if p[1][1] > p[0][1] { (0, 1) } else { (1, 0) };
    let (i2, i3) = if p[3][1] > p[2][1] { (2, 3) } else { (3, 2) };
    ([p[i1], p[i2], p[i3], p[i4]], side)
}

fn polygon_area_perimeter(b: &[Pt]) -> (f64, f64) {
    let (mut a, mut per) = (0.0, 0.0);
    for i in 0..b.len() {
        let (p, q) = (b[i], b[(i + 1) % b.len()]);
        a += p[0] * q[1] - q[0] * p[1];
        per += ((q[0] - p[0]).powi(2) + (q[1] - p[1]).powi(2)).sqrt();
    }
    (a.abs() / 2.0, per)
}

/// pyclipper's PyclipperOffset with JT_ROUND (arc tolerance 0.25) of a convex quadrilateral given in screen
/// clockwise order: coordinates truncated to integers on the way in, rounded on the way out.
fn unclip(b: &[Pt; 4], ratio: f64) -> Vec<Pt> {
    let (area, per) = polygon_area_perimeter(b);
    let delta = if per > 0.0 { area * ratio / per } else { 0.0 };
    let pts: Vec<Pt> = b.iter().map(|p| [p[0].trunc(), p[1].trunc()]).collect();
    let n = pts.len();
    let normal = |a: Pt, c: Pt| {
        let (dx, dy) = (c[0] - a[0], c[1] - a[1]);
        let l = (dx * dx + dy * dy).sqrt();
        if l == 0.0 { [0.0, 0.0] } else { [dy / l, -dx / l] }
    };
    let normals: Vec<Pt> = (0..n).map(|j| normal(pts[j], pts[(j + 1) % n])).collect();
    let arc_tol = 0.25f64;
    let y = if arc_tol > delta.abs() * 0.25 { delta.abs() * 0.25 } else { arc_tol };
    let mut steps = std::f64::consts::PI / (1.0 - y / delta.abs()).acos();
    if steps > delta.abs() * std::f64::consts::PI {
        steps = delta.abs() * std::f64::consts::PI;
    }
    let (sin, cos) = ((2.0 * std::f64::consts::PI / steps).sin(), (2.0 * std::f64::consts::PI / steps).cos());
    let steps_per_rad = steps / (2.0 * std::f64::consts::PI);
    let mut out = Vec::new();
    for k in 0..n {
        let j = (k + n - 1) % n; // the edge into vertex k
        let (nj, nk) = (normals[j], normals[k]);
        let sin_a = nj[0] * nk[1] - nk[0] * nj[1];
        let cos_a = nj[0] * nk[0] + nj[1] * nk[1];
        let a = sin_a.atan2(cos_a);
        let count = ((steps_per_rad * a.abs()).round() as i64).max(1);
        let s = if sin_a < 0.0 { -sin } else { sin };
        let (mut x, mut yv) = (nj[0], nj[1]);
        let p = pts[k];
        for _ in 0..count {
            out.push([(p[0] + x * delta).round(), (p[1] + yv * delta).round()]);
            let x2 = x;
            x = x * cos - s * yv;
            yv = x2 * s + yv * cos;
        }
        out.push([(p[0] + nk[0] * delta).round(), (p[1] + nk[1] * delta).round()]);
    }
    out
}

// ---------------------------------------------------------------- detection post-process (DB)

/// The borders of the foreground in a binary map, as OpenCV's findContours(RETR_LIST) finds them: the outer
/// border of each 8-connected component and the border of each hole in it (a 4-connected background region),
/// with the image's outermost pixels treated as background. Only each border's point set matters here.
fn contours(mask: &[u8], w: usize, h: usize) -> Vec<Vec<Pt>> {
    let mut m = mask.to_vec();
    for x in 0..w {
        m[x] = 0;
        m[(h - 1) * w + x] = 0;
    }
    for y in 0..h {
        m[y * w] = 0;
        m[y * w + w - 1] = 0;
    }
    let mut out = Vec::new();
    // Foreground components, 8-connected: their border pixels (a background 4-neighbour).
    let mut seen = vec![false; w * h];
    let border = |m: &[u8], x: usize, y: usize| m[y * w + x - 1] == 0 || m[y * w + x + 1] == 0 || m[(y - 1) * w + x] == 0 || m[(y + 1) * w + x] == 0;
    for start in 0..w * h {
        if m[start] == 0 || seen[start] {
            continue;
        }
        let mut stack = vec![start];
        seen[start] = true;
        let mut pts = Vec::new();
        while let Some(i) = stack.pop() {
            let (x, y) = (i % w, i / w);
            if border(&m, x, y) {
                pts.push([x as f64, y as f64]);
            }
            for dy in -1i64..=1 {
                for dx in -1i64..=1 {
                    let (nx, ny) = (x as i64 + dx, y as i64 + dy);
                    if nx < 0 || ny < 0 || nx >= w as i64 || ny >= h as i64 {
                        continue;
                    }
                    let ni = ny as usize * w + nx as usize;
                    if m[ni] != 0 && !seen[ni] {
                        seen[ni] = true;
                        stack.push(ni);
                    }
                }
            }
        }
        out.push(pts);
    }
    // Holes: 4-connected background regions not reaching the edge; their border is the foreground around them.
    // The edge pixels are all background and 4-connected to each other, so every region reaching the edge is the
    // one holding pixel 0: mark it seen first, then every background pixel left is in a hole.
    let mut seen = vec![false; w * h];
    let flood4 = |m: &[u8], seen: &mut [bool], start: usize, region: &mut Vec<usize>| {
        let mut stack = vec![start];
        seen[start] = true;
        while let Some(i) = stack.pop() {
            region.push(i);
            let (x, y) = (i % w, i / w);
            if x > 0 && m[i - 1] == 0 && !seen[i - 1] {
                seen[i - 1] = true;
                stack.push(i - 1);
            }
            if x + 1 < w && m[i + 1] == 0 && !seen[i + 1] {
                seen[i + 1] = true;
                stack.push(i + 1);
            }
            if y > 0 && m[i - w] == 0 && !seen[i - w] {
                seen[i - w] = true;
                stack.push(i - w);
            }
            if y + 1 < h && m[i + w] == 0 && !seen[i + w] {
                seen[i + w] = true;
                stack.push(i + w);
            }
        }
    };
    // The open background is most of the map: mark it a run of pixels at a time (a scanline fill).
    let mut seeds = vec![(0usize, 0usize)];
    while let Some((x, y)) = seeds.pop() {
        let row = y * w;
        if seen[row + x] {
            continue;
        }
        let (mut l, mut r) = (x, x);
        while l > 0 && m[row + l - 1] == 0 && !seen[row + l - 1] {
            l -= 1;
        }
        while r + 1 < w && m[row + r + 1] == 0 && !seen[row + r + 1] {
            r += 1;
        }
        seen[row + l..=row + r].iter_mut().for_each(|v| *v = true);
        for ny in [y.wrapping_sub(1), y + 1] {
            if ny >= h {
                continue;
            }
            let nrow = ny * w;
            let mut inside = false;
            for nx in l..=r {
                let open = m[nrow + nx] == 0 && !seen[nrow + nx];
                if open && !inside {
                    seeds.push((nx, ny));
                }
                inside = open;
            }
        }
    }
    for start in 0..w * h {
        if m[start] != 0 || seen[start] {
            continue;
        }
        let mut region = Vec::new();
        flood4(&m, &mut seen, start, &mut region);
        let mut pts = Vec::new();
        let mut added = std::collections::HashSet::new();
        for i in region {
            let (x, y) = (i % w, i / w);
            for (nx, ny) in [(x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)] {
                let ni = ny * w + nx;
                if m[ni] != 0 && added.insert(ni) {
                    pts.push([nx as f64, ny as f64]);
                }
            }
        }
        out.push(pts);
    }
    out
}

/// RapidOCR's box_score_fast: the mean probability inside the box (cv2.fillPoly of its integer corners).
fn box_score(pred: &[f32], w: usize, h: usize, b: &[Pt; 4]) -> f64 {
    let xs = b.iter().map(|p| p[0]);
    let ys = b.iter().map(|p| p[1]);
    let xmin = (xs.clone().fold(f64::MAX, f64::min).floor() as i64).clamp(0, w as i64 - 1);
    let xmax = (xs.fold(f64::MIN, f64::max).ceil() as i64).clamp(0, w as i64 - 1);
    let ymin = (ys.clone().fold(f64::MAX, f64::min).floor() as i64).clamp(0, h as i64 - 1);
    let ymax = (ys.fold(f64::MIN, f64::max).ceil() as i64).clamp(0, h as i64 - 1);
    let poly: Vec<Pt> = b.iter().map(|p| [((p[0] - xmin as f64) as i64) as f64, ((p[1] - ymin as f64) as i64) as f64]).collect();
    let mut orient = 0.0;
    for i in 0..4 {
        orient += cross(poly[0], poly[i], poly[(i + 1) % 4]);
    }
    let (mut sum, mut n) = (0.0f64, 0usize);
    for y in 0..=(ymax - ymin) {
        for x in 0..=(xmax - xmin) {
            let p = [x as f64, y as f64];
            let inside = (0..4).all(|i| {
                let c = cross(poly[i], poly[(i + 1) % 4], p);
                if orient >= 0.0 { c >= -1e-9 } else { c <= 1e-9 }
            });
            if inside {
                sum += pred[(y + ymin) as usize * w + (x + xmin) as usize] as f64;
                n += 1;
            }
        }
    }
    if n == 0 { 0.0 } else { sum / n as f64 }
}

const DET_THRESH: f32 = 0.3;
const BOX_THRESH: f64 = 0.5;
const UNCLIP_RATIO: f64 = 1.6;
const MIN_SIZE: f64 = 3.0;
const MAX_CANDIDATES: usize = 1000;

/// DBPostProcess: probability map (mh x mw) -> text boxes in an image of dw x dh, as integer corners.
fn db_boxes(pred: &[f32], mw: usize, mh: usize, dw: usize, dh: usize) -> Vec<[Pt; 4]> {
    let seg: Vec<u8> = pred.iter().map(|&p| (p > DET_THRESH) as u8).collect();
    // cv2.dilate with a 2x2 kernel (anchor at its centre): each pixel takes the max of itself, left, up, up-left.
    let mut mask = vec![0u8; mw * mh];
    for y in 0..mh {
        for x in 0..mw {
            let mut v = seg[y * mw + x];
            if x > 0 {
                v |= seg[y * mw + x - 1];
            }
            if y > 0 {
                v |= seg[(y - 1) * mw + x];
                if x > 0 {
                    v |= seg[(y - 1) * mw + x - 1];
                }
            }
            mask[y * mw + x] = v;
        }
    }
    let mut boxes = Vec::new();
    for c in contours(&mask, mw, mh).into_iter().take(MAX_CANDIDATES) {
        if c.is_empty() {
            continue;
        }
        let (b, side) = mini_box(&c);
        if side < MIN_SIZE {
            continue;
        }
        if BOX_THRESH > box_score(pred, mw, mh, &b) {
            continue;
        }
        let ex = unclip(&b, UNCLIP_RATIO);
        let (b, side) = mini_box(&ex);
        if side < MIN_SIZE + 2.0 {
            continue;
        }
        let sc = |v: f64, n: usize, d: usize| rint(v / n as f64 * d as f64).clamp(0.0, d as f64);
        let b = b.map(|p| [sc(p[0], mw, dw), sc(p[1], mh, dh)]);
        // filter_det_res: corners clockwise from top-left, clipped, and not too thin.
        let mut s = b.to_vec();
        s.sort_by(|a, c| a[0].partial_cmp(&c[0]).unwrap());
        let (mut l, mut r) = ([s[0], s[1]], [s[2], s[3]]);
        l.sort_by(|a, c| a[1].partial_cmp(&c[1]).unwrap());
        r.sort_by(|a, c| a[1].partial_cmp(&c[1]).unwrap());
        let clip = |p: Pt| [p[0].max(0.0).min(dw as f64 - 1.0).trunc(), p[1].max(0.0).min(dh as f64 - 1.0).trunc()];
        let q = [clip(l[0]), clip(r[0]), clip(r[1]), clip(l[1])];
        let dist = |a: Pt, b: Pt| ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt();
        if dist(q[0], q[1]) as i64 <= 3 || dist(q[0], q[3]) as i64 <= 3 {
            continue;
        }
        boxes.push(q);
    }
    // sorted_boxes: top to bottom, and left to right within a row (boxes less than 10 px apart in y).
    let mut order: Vec<usize> = (0..boxes.len()).collect();
    order.sort_by(|&a, &b| boxes[a][0][1].partial_cmp(&boxes[b][0][1]).unwrap());
    let mut line = vec![0usize; order.len()];
    for i in 1..order.len() {
        let dy = boxes[order[i]][0][1] - boxes[order[i - 1]][0][1];
        line[i] = line[i - 1] + (dy >= 10.0) as usize;
    }
    let mut idx: Vec<usize> = (0..order.len()).collect();
    idx.sort_by(|&a, &b| line[a].cmp(&line[b]).then(boxes[order[a]][0][0].partial_cmp(&boxes[order[b]][0][0]).unwrap()));
    idx.into_iter().map(|i| boxes[order[i]]).collect()
}

// ---------------------------------------------------------------- crop (cv2.warpPerspective, INTER_CUBIC)

/// The homography taking `from` to `to` (four point pairs).
fn homography(from: &[Pt; 4], to: &[Pt; 4]) -> [f64; 9] {
    let mut a = [[0f64; 9]; 8];
    for i in 0..4 {
        let ([x, y], [u, v]) = (from[i], to[i]);
        a[i] = [x, y, 1.0, 0.0, 0.0, 0.0, -x * u, -y * u, u];
        a[i + 4] = [0.0, 0.0, 0.0, x, y, 1.0, -x * v, -y * v, v];
    }
    for c in 0..8 {
        let p = (c..8).max_by(|&i, &j| a[i][c].abs().partial_cmp(&a[j][c].abs()).unwrap()).unwrap();
        a.swap(c, p);
        let d = a[c][c];
        if d.abs() < 1e-12 {
            return [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        }
        for v in a[c][c..].iter_mut() {
            *v /= d;
        }
        let pivot = a[c];
        for (r, row) in a.iter_mut().enumerate() {
            if r != c {
                let f = row[c];
                for (v, p) in row[c..].iter_mut().zip(&pivot[c..]) {
                    *v -= f * p;
                }
            }
        }
    }
    let m: Vec<f64> = (0..8).map(|i| a[i][8]).collect();
    [m[0], m[1], m[2], m[3], m[4], m[5], m[6], m[7], 1.0]
}

fn cubic_coeffs(x: f32) -> [f32; 4] {
    const A: f32 = -0.75;
    let c0 = ((A * (x + 1.0) - 5.0 * A) * (x + 1.0) + 8.0 * A) * (x + 1.0) - 4.0 * A;
    let c1 = ((A + 2.0) * x - (A + 3.0)) * x * x + 1.0;
    let c2 = ((A + 2.0) * (1.0 - x) - (A + 3.0)) * (1.0 - x) * (1.0 - x) + 1.0;
    [c0, c1, c2, 1.0 - c0 - c1 - c2]
}

/// OpenCV's bicubic remap table: 32 x 32 sub-pixel positions, 16 weights each, summing to 32768.
fn cubic_table() -> &'static Vec<[i32; 16]> {
    static T: OnceLock<Vec<[i32; 16]>> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = Vec::with_capacity(1024);
        for iy in 0..32 {
            let cy = cubic_coeffs(iy as f32 / 32.0);
            for ix in 0..32 {
                let cx = cubic_coeffs(ix as f32 / 32.0);
                let mut w = [0i32; 16];
                let mut sum = 0;
                for k1 in 0..4 {
                    for k2 in 0..4 {
                        let v = cy[k1] * cx[k2];
                        w[k1 * 4 + k2] = rint((v * 32768.0) as f64) as i32;
                        sum += w[k1 * 4 + k2];
                    }
                }
                if sum != 32768 {
                    let diff = sum - 32768;
                    let (mut mk, mut big) = ((1, 1), (1, 1));
                    for k1 in 1..3 {
                        for k2 in 1..3 {
                            if w[k1 * 4 + k2] < w[mk.0 * 4 + mk.1] {
                                mk = (k1, k2);
                            } else if w[k1 * 4 + k2] > w[big.0 * 4 + big.1] {
                                big = (k1, k2);
                            }
                        }
                    }
                    if diff < 0 {
                        w[big.0 * 4 + big.1] -= diff;
                    } else {
                        w[mk.0 * 4 + mk.1] -= diff;
                    }
                }
                t.push(w);
            }
        }
        t
    })
}

/// get_rotate_crop_image: the text box straightened into its own image (rotated upright if it is tall).
fn crop_box(img: &Img, b: &[Pt; 4]) -> Img {
    let d = |a: Pt, c: Pt| ((a[0] - c[0]).powi(2) + (a[1] - c[1]).powi(2)).sqrt();
    let cw = d(b[0], b[1]).max(d(b[2], b[3])) as usize;
    let ch = d(b[0], b[3]).max(d(b[1], b[2])) as usize;
    let (cw, ch) = (cw.max(1), ch.max(1));
    let dst = [[0.0, 0.0], [cw as f64, 0.0], [cw as f64, ch as f64], [0.0, ch as f64]];
    let m = homography(&dst, b); // destination pixel -> source position
    let tab = cubic_table();
    let mut out = vec![0u8; cw * ch * 3];
    let clampx = |v: i64| v.clamp(0, img.w as i64 - 1) as usize;
    let clampy = |v: i64| v.clamp(0, img.h as i64 - 1) as usize;
    for y in 0..ch {
        for x in 0..cw {
            let (xf, yf) = (x as f64, y as f64);
            let wv = m[6] * xf + m[7] * yf + m[8];
            let wv = if wv != 0.0 { 32.0 / wv } else { 0.0 };
            let fx = ((m[0] * xf + m[1] * yf + m[2]) * wv).clamp(i32::MIN as f64, i32::MAX as f64);
            let fy = ((m[3] * xf + m[4] * yf + m[5]) * wv).clamp(i32::MIN as f64, i32::MAX as f64);
            let (xi, yi) = (rint(fx) as i64, rint(fy) as i64);
            let (sx, sy) = ((xi >> 5) - 1, (yi >> 5) - 1);
            let w = &tab[((yi & 31) * 32 + (xi & 31)) as usize];
            // The 4 x 4 source pixels (clamped to the image), read once for all three channels.
            let xs = [0, 1, 2, 3].map(|k| clampx(sx + k) * 3);
            // In i32: the weights' absolute values sum to under 2 x 32768, times 255 at most.
            let mut sum = [0i32; 3];
            for k1 in 0..4 {
                let row = &img.data[clampy(sy + k1 as i64) * img.w * 3..];
                for k2 in 0..4 {
                    let (wt, p) = (w[k1 * 4 + k2], &row[xs[k2]..xs[k2] + 3]);
                    sum[0] += wt * p[0] as i32;
                    sum[1] += wt * p[1] as i32;
                    sum[2] += wt * p[2] as i32;
                }
            }
            for c in 0..3 {
                out[(y * cw + x) * 3 + c] = ((sum[c] + (1 << 14)) >> 15).clamp(0, 255) as u8;
            }
        }
    }
    let crop = Img { w: cw, h: ch, data: out };
    if ch as f64 / cw as f64 >= 1.5 { crop.rot90() } else { crop }
}

// ---------------------------------------------------------------- the models

/// One ONNX model.
struct Net {
    session: Mutex<ort::session::Session>,
}

impl Net {
    fn load(path: &std::path::Path) -> anyhow::Result<Net> {
        let env = ort_env()?;
        let err = |e: String| anyhow::anyhow!("OCR model {}: {e}", path.display());
        // `ort` asks ONNX Runtime to pick devices for efficiency unless told otherwise; RapidOCR's sessions run on the
        // CPU provider as given, so ask for the CPU default (no speed difference measured).
        let session = ort::session::Session::builder(env)
            .map_err(|e| err(e.to_string()))?
            .with_auto_device(ort::session::builder::AutoDevicePolicy::Default)
            .map_err(|e| err(e.to_string()))?
            .with_intra_threads(2)
            .map_err(|e| err(e.to_string()))?
            .with_inter_threads(1)
            .map_err(|e| err(e.to_string()))?
            // No spin-waiting: a pool that spins after its run takes the CPU from the next model (the three run in
            // turn) and from the other sweeps in parallel; with it the recognizer ran up to 1.8x slower.
            .with_intra_op_spinning(false)
            .map_err(|e| err(e.to_string()))?
            .commit_from_file(path)
            .map_err(|e| err(e.to_string()))?;
        Ok(Net { session: Mutex::new(session) })
    }

    /// Run on an NCHW batch and hand the first output's shape and values to `f` (read in place: the recognizer's
    /// output is batch x steps x ~18000 classes, too big to copy for each batch).
    fn run<R>(&self, shape: [usize; 4], data: Vec<f32>, f: impl FnOnce(&[usize], &[f32]) -> R) -> anyhow::Result<R> {
        let t = ort::value::Tensor::from_array((shape, data))?;
        let mut s = self.session.lock().unwrap();
        let out = s.run(ort::inputs![t])?;
        let (sh, v) = out[0].try_extract_tensor::<f32>()?;
        let sh: Vec<usize> = sh.iter().map(|&d| d as usize).collect();
        Ok(f(&sh, v))
    }

    fn metadata(&self, key: &str) -> Option<String> {
        let s = self.session.lock().unwrap();
        s.metadata().ok()?.custom(key)
    }
}

/// The ONNX Runtime library: $ORT_DYLIB_PATH, else /usr/local/lib/libonnxruntime.so.
fn ort_env() -> anyhow::Result<&'static ort::environment::Environment> {
    static ENV: OnceLock<Result<ort::environment::Environment, String>> = OnceLock::new();
    let r = ENV.get_or_init(|| {
        let lib = crate::config::get().paths.onnxruntime.display().to_string();
        let b = ort::init_from(&lib).map_err(|e| format!("ONNX Runtime {lib}: {e}"))?;
        b.with_name("disc-ripper").with_telemetry(false).build().map_err(|e| format!("ONNX Runtime: {e}"))
    });
    match r {
        Ok(e) => Ok(e),
        Err(e) => anyhow::bail!("{e}"),
    }
}

/// Whether text can be read here: the runtime library and the three models are where the settings say.
/// Err names what is missing and how to point at it.
pub fn check() -> Result<(), String> {
    let p = &crate::config::get().paths;
    let mut missing = Vec::new();
    if !p.onnxruntime.is_file() {
        missing.push(format!("ONNX Runtime {} (paths.onnxruntime, env ORT_DYLIB_PATH)", p.onnxruntime.display()));
    }
    for m in [DET_MODEL, CLS_MODEL, REC_MODEL] {
        if !p.ocr_models.join(m).is_file() {
            missing.push(format!("{} (paths.ocr_models, env DR_OCR_MODELS)", p.ocr_models.join(m).display()));
        }
    }
    if missing.is_empty() { Ok(()) } else { Err(format!("OCR unavailable, missing: {}", missing.join("; "))) }
}

/// The folder holding the three models.
pub fn models_dir() -> PathBuf {
    crate::config::get().paths.ocr_models.clone()
}

pub const DET_MODEL: &str = "PP-OCRv6_det_small.onnx";
pub const CLS_MODEL: &str = "ch_ppocr_mobile_v2.0_cls_mobile.onnx";
pub const REC_MODEL: &str = "PP-OCRv6_rec_small.onnx";

/// RapidOCR's Global.text_score: lines read with less confidence are dropped.
pub const TEXT_SCORE: f32 = 0.5;

pub struct Ocr {
    det: Net,
    cls: Net,
    rec: Net,
    /// CTC classes: "blank", the dictionary, " ".
    chars: Vec<String>,
}

/// To CHW floats, (v / 255 - 0.5) / 0.5, into a zero-padded slot `pad_w` wide.
fn push_chw(img: &Img, pad_w: usize, out: &mut Vec<f32>) {
    let start = out.len();
    out.resize(start + 3 * img.h * pad_w, 0.0);
    for c in 0..3 {
        for y in 0..img.h {
            for x in 0..img.w {
                out[start + (c * img.h + y) * pad_w + x] = (img.px(x, y, c) as f32 / 255.0 - 0.5) / 0.5;
            }
        }
    }
}

impl Ocr {
    pub fn load() -> anyhow::Result<Ocr> {
        let dir = models_dir();
        let det = Net::load(&dir.join(DET_MODEL))?;
        let cls = Net::load(&dir.join(CLS_MODEL))?;
        let rec = Net::load(&dir.join(REC_MODEL))?;
        let dict = rec.metadata("character").ok_or_else(|| anyhow::anyhow!("{REC_MODEL} has no character list"))?;
        let mut chars = vec!["blank".to_string()];
        chars.extend(dict.lines().map(String::from));
        chars.push(" ".into());
        Ok(Ocr { det, cls, rec, chars })
    }

    /// Text boxes in an image, detected at most `limit_side_len` px on the longer side (Det.limit_type max).
    fn detect(&self, img: &Img, limit_side_len: usize) -> anyhow::Result<Vec<[Pt; 4]>> {
        let (h, w) = (img.h, img.w);
        let ratio = if h.max(w) > limit_side_len { limit_side_len as f64 / if h > w { h } else { w } as f64 } else { 1.0 };
        let rh = (rint((h as f64 * ratio).trunc() / 32.0) * 32.0) as usize;
        let rw = (rint((w as f64 * ratio).trunc() / 32.0) * 32.0) as usize;
        if rh == 0 || rw == 0 {
            return Ok(vec![]);
        }
        let mut t = Instant::now();
        let r = resize_linear(img, rw, rh);
        let mut x = Vec::new();
        push_chw(&r, rw, &mut x);
        prof::lap(2, &mut t);
        self.det.run([1, 3, rh, rw], x, |sh, pred| {
            prof::lap(3, &mut t);
            let (mh, mw) = (sh[2], sh[3]);
            let b = db_boxes(&pred[..mh * mw], mw, mh, w, h);
            prof::lap(4, &mut t);
            b
        })
    }

    /// Turn lines the classifier reads as upside down (180 degrees, score above 0.9).
    fn classify(&self, crops: &mut [Img]) -> anyhow::Result<()> {
        let mut idx: Vec<usize> = (0..crops.len()).collect();
        idx.sort_by(|&a, &b| (crops[a].w as f64 / crops[a].h as f64).partial_cmp(&(crops[b].w as f64 / crops[b].h as f64)).unwrap());
        for batch in idx.chunks(6) {
            let mut t = Instant::now();
            let mut x = Vec::new();
            for &i in batch {
                let mut im = crops[i].clone();
                // The v2.0 classifier reads the middle of a long line at its own aspect ratio.
                let keep_w = (im.h as f64 * 192.0 / 48.0).ceil() as usize;
                if im.w > keep_w {
                    im = im.crop_cols((im.w - keep_w) / 2, keep_w);
                }
                let ratio = im.w as f64 / im.h as f64;
                let rw = if (48.0 * ratio).ceil() > 192.0 { 192 } else { (48.0 * ratio).ceil() as usize };
                push_chw(&resize_linear(&im, rw.max(1), 48), 192, &mut x);
            }
            prof::lap(6, &mut t);
            let p = self.cls.run([batch.len(), 3, 48, 192], x, |_, p| p[..batch.len() * 2].to_vec())?;
            prof::lap(7, &mut t);
            for (k, &i) in batch.iter().enumerate() {
                let (p0, p1) = (p[k * 2], p[k * 2 + 1]);
                if p1 > p0 && p1 > 0.9 {
                    crops[i] = crops[i].rot180();
                }
            }
        }
        Ok(())
    }

    /// CTC-decode each line: (text, mean character probability), both as RapidOCR rounds them.
    fn recognize(&self, crops: &[Img]) -> anyhow::Result<Vec<(String, f32)>> {
        let mut res = vec![(String::new(), 0.0f32); crops.len()];
        let mut idx: Vec<usize> = (0..crops.len()).collect();
        idx.sort_by(|&a, &b| (crops[a].w as f64 / crops[a].h as f64).partial_cmp(&(crops[b].w as f64 / crops[b].h as f64)).unwrap());
        for batch in idx.chunks(6) {
            let mut tm = Instant::now();
            let mut max_wh = 320.0 / 48.0;
            for &i in batch {
                max_wh = f64::max(max_wh, crops[i].w as f64 / crops[i].h as f64);
            }
            let img_w = (48.0 * max_wh) as usize;
            let mut x = Vec::new();
            for &i in batch {
                let ratio = crops[i].w as f64 / crops[i].h as f64;
                let rw = if (48.0 * ratio).ceil() > img_w as f64 { img_w } else { (48.0 * ratio).ceil() as usize };
                push_chw(&resize_linear(&crops[i], rw.max(1), 48), img_w, &mut x);
            }
            prof::lap(8, &mut tm);
            self.rec.run([batch.len(), 3, 48, img_w], x, |sh, p| {
                prof::lap(9, &mut tm);
                let (t, c) = (sh[1], sh[2]);
                for (k, &i) in batch.iter().enumerate() {
                    let mut text = String::new();
                    let mut confs: Vec<f64> = Vec::new();
                    let mut prev = usize::MAX;
                    for step in 0..t {
                        let row = &p[(k * t + step) * c..(k * t + step + 1) * c];
                        let (mut best, mut bv) = (0usize, f32::NEG_INFINITY);
                        for (j, &v) in row.iter().enumerate() {
                            if v > bv {
                                best = j;
                                bv = v;
                            }
                        }
                        if best != prev && best != 0 {
                            text.push_str(self.chars.get(best).map(String::as_str).unwrap_or(""));
                            confs.push(rint(bv as f64 * 1e5) / 1e5);
                        }
                        prev = best;
                    }
                    let score = if confs.is_empty() { 0.0 } else { confs.iter().sum::<f64>() / confs.len() as f64 };
                    res[i] = (text, (rint(score * 1e5) / 1e5) as f32);
                }
            })?;
            prof::lap(10, &mut tm);
        }
        Ok(res)
    }

    /// Every line of text in an image, in reading order, with its score: RapidOCR's output before its
    /// text_score cut-off is applied by the caller (lines with empty text are already dropped).
    pub fn read_scored(&self, rgb: &image::RgbImage, limit_side_len: usize) -> anyhow::Result<Vec<(String, f32)>> {
        Ok(self.read_boxes(rgb, limit_side_len)?.into_iter().map(|(t, s, _)| (t, s)).collect())
    }

    /// As `read_scored`, with each line's bounding box [x0, y0, x1, y1] in the given image's pixels.
    pub fn read_boxes(&self, rgb: &image::RgbImage, limit_side_len: usize) -> anyhow::Result<Vec<(String, f32, [f64; 4])>> {
        prof::count_call();
        let mut t = Instant::now();
        let mut img = Img::from_rgb(rgb);
        prof::lap(0, &mut t);
        // Global preprocessing: sides within 30-2000 px (multiples of 32 when resized), and vertical padding of
        // very wide or short images.
        let (h, w) = (img.h, img.w);
        let (w0, h0) = (w as f64, h as f64);
        let fit = |img: &Img, ratio: f64| {
            let rh = (rint((img.h as f64 * ratio).trunc() / 32.0) * 32.0) as usize;
            let rw = (rint((img.w as f64 * ratio).trunc() / 32.0) * 32.0) as usize;
            resize_linear(img, rw.max(1), rh.max(1))
        };
        if h.max(w) > 2000 {
            img = fit(&img, 2000.0 / h.max(w) as f64);
        }
        if img.h.min(img.w) < 30 {
            let m = img.h.min(img.w) as f64;
            img = fit(&img, 30.0 / m);
        }
        let mut pad_y = 0.0;
        if img.h <= 30 || img.w as f64 / img.h as f64 > 8.0 {
            let new_h = ((img.w as f64 / 8.0) as usize).max(30) * 2;
            let pad = (new_h as i64 - img.h as i64).unsigned_abs() as usize / 2;
            let mut data = vec![0u8; pad * img.w * 3];
            data.extend_from_slice(&img.data);
            data.extend(std::iter::repeat_n(0u8, pad * img.w * 3));
            img = Img { w: img.w, h: img.h + 2 * pad, data };
            pad_y = pad as f64;
        }
        let (sx, sy) = (w0 / img.w as f64, h0 / (img.h as f64 - 2.0 * pad_y));
        prof::lap(1, &mut t);
        let boxes = self.detect(&img, limit_side_len)?;
        if boxes.is_empty() {
            return Ok(vec![]);
        }
        let mut t = Instant::now();
        let mut crops: Vec<Img> = boxes.iter().map(|b| crop_box(&img, b)).collect();
        prof::lap(5, &mut t);
        self.classify(&mut crops)?;
        let lines = self.recognize(&crops)?;
        Ok(lines
            .into_iter()
            .zip(&boxes)
            .filter(|((t, s), _)| !t.trim().is_empty() && *s >= TEXT_SCORE)
            .map(|((t, s), b)| {
                let xs = b.iter().map(|p| p[0]);
                let ys = b.iter().map(|p| p[1] - pad_y);
                let (x0, x1) = (xs.clone().fold(f64::MAX, f64::min), xs.fold(f64::MIN, f64::max));
                let (y0, y1) = (ys.clone().fold(f64::MAX, f64::min), ys.fold(f64::MIN, f64::max));
                (t, s, [x0 * sx, y0 * sy, x1 * sx, y1 * sy])
            })
            .collect())
    }
}

/// An engine of its own for one sweep at a time: the models run behind a lock, so sweeps run side by side
/// (title_text's workers) would otherwise wait for each other. Engines are loaded when first needed and reused.
pub struct Lease(&'static Ocr);

impl std::ops::Deref for Lease {
    type Target = Ocr;
    fn deref(&self) -> &Ocr {
        self.0
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        idle().lock().unwrap().push(self.0);
    }
}

fn idle() -> &'static Mutex<Vec<&'static Ocr>> {
    static IDLE: OnceLock<Mutex<Vec<&'static Ocr>>> = OnceLock::new();
    IDLE.get_or_init(|| Mutex::new(Vec::new()))
}

pub fn lease() -> anyhow::Result<Lease> {
    let free = idle().lock().unwrap().pop();
    match free {
        Some(e) => Ok(Lease(e)),
        None => Ok(Lease(Box::leak(Box::new(Ocr::load()?)))),
    }
}

/// The OCR models, loaded once.
pub fn engine() -> anyhow::Result<&'static Ocr> {
    static ENGINE: OnceLock<Result<Ocr, String>> = OnceLock::new();
    match ENGINE.get_or_init(|| Ocr::load().map_err(|e| format!("{e:#}"))) {
        Ok(e) => Ok(e),
        Err(e) => anyhow::bail!("{e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_identity_and_halving() {
        let img = Img { w: 4, h: 2, data: (0..24).map(|v| (v * 10) as u8).collect() };
        assert_eq!(resize_linear(&img, 4, 2).data, img.data);
        let half = resize_linear(&img, 2, 1);
        assert_eq!(half.w * half.h * 3, half.data.len());
    }

    #[test]
    fn min_rect_of_square_blob() {
        let pts: Vec<Pt> = vec![[1.0, 1.0], [5.0, 1.0], [5.0, 3.0], [1.0, 3.0]];
        let (b, side) = mini_box(&pts);
        assert_eq!(side, 2.0);
        assert_eq!(b[0], [1.0, 1.0]);
        assert_eq!(b[2], [5.0, 3.0]);
    }

    #[test]
    fn unclip_grows_each_side() {
        let b = [[10.0, 10.0], [50.0, 10.0], [50.0, 20.0], [10.0, 20.0]];
        let (r, side) = mini_box(&unclip(&b, 1.6));
        // d = 400 * 1.6 / 100 = 6.4 on every side
        assert!((side - 22.8).abs() < 1.1, "{side}");
        assert!((r[0][0] - 3.6).abs() < 1.1 && (r[0][1] - 3.6).abs() < 1.1, "{r:?}");
    }

    // The previous implementations (before the dr-0uk speed-ups), to check the faster ones give the same results.
    fn rint_ref(x: f64) -> f64 {
        let r = x.round();
        if (x - x.trunc()).abs() == 0.5 { 2.0 * (x / 2.0).round() } else { r }
    }

    fn contours_ref(mask: &[u8], w: usize, h: usize) -> Vec<Vec<Pt>> {
        let mut m = mask.to_vec();
        for x in 0..w {
            m[x] = 0;
            m[(h - 1) * w + x] = 0;
        }
        for y in 0..h {
            m[y * w] = 0;
            m[y * w + w - 1] = 0;
        }
        let mut out = Vec::new();
        // Foreground components, 8-connected: their border pixels (a background 4-neighbour).
        let mut seen = vec![false; w * h];
        let border = |m: &[u8], x: usize, y: usize| m[y * w + x - 1] == 0 || m[y * w + x + 1] == 0 || m[(y - 1) * w + x] == 0 || m[(y + 1) * w + x] == 0;
        for start in 0..w * h {
            if m[start] == 0 || seen[start] {
                continue;
            }
            let mut stack = vec![start];
            seen[start] = true;
            let mut pts = Vec::new();
            while let Some(i) = stack.pop() {
                let (x, y) = (i % w, i / w);
                if border(&m, x, y) {
                    pts.push([x as f64, y as f64]);
                }
                for dy in -1i64..=1 {
                    for dx in -1i64..=1 {
                        let (nx, ny) = (x as i64 + dx, y as i64 + dy);
                        if nx < 0 || ny < 0 || nx >= w as i64 || ny >= h as i64 {
                            continue;
                        }
                        let ni = ny as usize * w + nx as usize;
                        if m[ni] != 0 && !seen[ni] {
                            seen[ni] = true;
                            stack.push(ni);
                        }
                    }
                }
            }
            out.push(pts);
        }
        // Holes: 4-connected background regions not reaching the edge; their border is the foreground around them.
        let mut seen = vec![false; w * h];
        for start in 0..w * h {
            if m[start] != 0 || seen[start] {
                continue;
            }
            let mut stack = vec![start];
            seen[start] = true;
            let mut region = Vec::new();
            let mut open = false;
            while let Some(i) = stack.pop() {
                let (x, y) = (i % w, i / w);
                region.push(i);
                if x == 0 || y == 0 || x == w - 1 || y == h - 1 {
                    open = true;
                }
                for (dx, dy) in [(-1i64, 0i64), (1, 0), (0, -1), (0, 1)] {
                    let (nx, ny) = (x as i64 + dx, y as i64 + dy);
                    if nx < 0 || ny < 0 || nx >= w as i64 || ny >= h as i64 {
                        continue;
                    }
                    let ni = ny as usize * w + nx as usize;
                    if m[ni] == 0 && !seen[ni] {
                        seen[ni] = true;
                        stack.push(ni);
                    }
                }
            }
            if open {
                continue;
            }
            let mut pts = Vec::new();
            let mut added = std::collections::HashSet::new();
            for i in region {
                let (x, y) = (i % w, i / w);
                for (nx, ny) in [(x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)] {
                    let ni = ny * w + nx;
                    if m[ni] != 0 && added.insert(ni) {
                        pts.push([nx as f64, ny as f64]);
                    }
                }
            }
            out.push(pts);
        }
        out
    }

    fn crop_box_ref(img: &Img, b: &[Pt; 4]) -> Img {
        let d = |a: Pt, c: Pt| ((a[0] - c[0]).powi(2) + (a[1] - c[1]).powi(2)).sqrt();
        let cw = d(b[0], b[1]).max(d(b[2], b[3])) as usize;
        let ch = d(b[0], b[3]).max(d(b[1], b[2])) as usize;
        let (cw, ch) = (cw.max(1), ch.max(1));
        let dst = [[0.0, 0.0], [cw as f64, 0.0], [cw as f64, ch as f64], [0.0, ch as f64]];
        let m = homography(&dst, b); // destination pixel -> source position
        let tab = cubic_table();
        let mut out = vec![0u8; cw * ch * 3];
        let clampx = |v: i64| v.clamp(0, img.w as i64 - 1) as usize;
        let clampy = |v: i64| v.clamp(0, img.h as i64 - 1) as usize;
        for y in 0..ch {
            for x in 0..cw {
                let (xf, yf) = (x as f64, y as f64);
                let wv = m[6] * xf + m[7] * yf + m[8];
                let wv = if wv != 0.0 { 32.0 / wv } else { 0.0 };
                let fx = ((m[0] * xf + m[1] * yf + m[2]) * wv).clamp(i32::MIN as f64, i32::MAX as f64);
                let fy = ((m[3] * xf + m[4] * yf + m[5]) * wv).clamp(i32::MIN as f64, i32::MAX as f64);
                let (xi, yi) = (rint_ref(fx) as i64, rint_ref(fy) as i64);
                let (sx, sy) = ((xi >> 5) - 1, (yi >> 5) - 1);
                let w = &tab[((yi & 31) * 32 + (xi & 31)) as usize];
                for c in 0..3 {
                    let mut sum = 0i64;
                    for k1 in 0..4 {
                        let yy = clampy(sy + k1 as i64);
                        for k2 in 0..4 {
                            sum += w[k1 * 4 + k2] as i64 * img.px(clampx(sx + k2 as i64), yy, c) as i64;
                        }
                    }
                    out[(y * cw + x) * 3 + c] = ((sum + (1 << 14)) >> 15).clamp(0, 255) as u8;
                }
            }
        }
        let crop = Img { w: cw, h: ch, data: out };
        if ch as f64 / cw as f64 >= 1.5 { crop.rot90() } else { crop }
    }


    /// A small deterministic pseudo-random sequence (xorshift).
    fn rng(seed: u64) -> impl FnMut() -> u64 {
        let mut x = seed;
        move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        }
    }

    #[test]
    fn rint_matches_half_to_even() {
        let mut r = rng(7);
        let mut xs: Vec<f64> = (-40..40).map(|i| i as f64 * 0.25).collect();
        xs.extend((0..10000).map(|_| (r() % 2_000_000) as f64 / 64.0 - 15625.0));
        for x in xs {
            assert_eq!(rint(x).to_bits(), rint_ref(x).to_bits(), "{x}");
        }
    }

    #[test]
    fn contours_match_previous() {
        let mut r = rng(11);
        for case in 0..300 {
            let (w, h) = (3 + (r() % 60) as usize, 3 + (r() % 40) as usize);
            // Blobs of different densities, so that there are holes, nested components and touching edges.
            let density = 1 + r() % 9;
            let mask: Vec<u8> = (0..w * h).map(|_| (r() % 10 < density) as u8).collect();
            let a = contours(&mask, w, h);
            let b = contours_ref(&mask, w, h);
            assert_eq!(a.len(), b.len(), "case {case}");
            for (ca, cb) in a.iter().zip(&b) {
                let (mut ca, mut cb) = (ca.clone(), cb.clone());
                ca.sort_by(|p, q| p.partial_cmp(q).unwrap());
                cb.sort_by(|p, q| p.partial_cmp(q).unwrap());
                assert_eq!(ca, cb, "case {case}");
            }
        }
    }

    #[test]
    fn crop_matches_previous() {
        let mut r = rng(3);
        let (w, h) = (97, 61);
        let img = Img { w, h, data: (0..w * h * 3).map(|_| r() as u8).collect() };
        for case in 0..200 {
            let mut f = || (r() % 2000) as f64 / 10.0 - 50.0;
            let b = [[f(), f()], [f(), f()], [f(), f()], [f(), f()]];
            let (a, c) = (crop_box(&img, &b), crop_box_ref(&img, &b));
            assert_eq!((a.w, a.h), (c.w, c.h), "case {case}");
            assert!(a.data == c.data, "case {case}");
        }
    }
}
