//! Text subtitles as Blu-ray Presentation Graphics: overlapping pictures are partitioned into
//! non-overlapping display intervals (composited per interval so simultaneous cues stay visible
//! together), in the `.sup` layout of [`crate::igs`]. Segment timestamps follow the decode-time
//! rules tsMuxeR 2.7.0 applied to the same cues (plane clear 32 MB/s, object decode 16 MB/s;
//! verified against its output).

use std::borrow::Cow;

use rayon::prelude::*;

use crate::igs::{ods_segments, rgb_to_ycrcb, rle_encode, segment, IgObject};
use crate::subpic::Picture;
use crate::textsub::{render_cue_on, Canvas, Cue};

/// Earliest cue start: the epoch's decode time must stay after zero.
const MIN_START: f64 = 0.1;

fn ticks(num: u64, rate: u64) -> u32 {
    (num * 90_000).div_ceil(rate) as u32
}

struct Interval<'a> {
    start: u32,
    end: u32,
    active: Vec<&'a Picture>,
}

/// Composites `active` pictures onto their union bounding box, clamped to `canvas_size`.
fn composite_pictures(active: &[&Picture], canvas_size: (u32, u32)) -> Option<(image::RgbaImage, u32, u32)> {
    let (cw, ch) = canvas_size;
    let x0 = active.iter().map(|p| p.x).min()?;
    let y0 = active.iter().map(|p| p.y).min()?;
    let x1 = active.iter().map(|p| p.x + p.image.width()).max()?.min(cw);
    let y1 = active.iter().map(|p| p.y + p.image.height()).max()?.min(ch);
    let (bw, bh) = (x1.saturating_sub(x0), y1.saturating_sub(y0));
    if bw == 0 || bh == 0 {
        return None;
    }
    let mut out = image::RgbaImage::new(bw, bh);
    for p in active {
        let ox = p.x - x0;
        let oy = p.y - y0;
        for (py, row) in p.image.rows().enumerate() {
            let dy = oy + py as u32;
            if dy >= bh {
                break;
            }
            for (px, &src) in row.enumerate() {
                let dx = ox + px as u32;
                if dx >= bw {
                    break;
                }
                let sa = src.0[3] as u32;
                if sa == 0 {
                    continue;
                }
                let dst = out.get_pixel_mut(dx, dy);
                let da = dst.0[3] as u32;
                if sa == 255 || da == 0 {
                    *dst = src;
                } else {
                    let inv = 255 - sa;
                    let out_a = sa + (da * inv + 127) / 255;
                    if out_a > 0 {
                        for c in 0..3 {
                            dst.0[c] = ((src.0[c] as u32 * sa * 255 + dst.0[c] as u32 * da * inv + out_a * 127) / (out_a * 255)).min(255) as u8;
                        }
                        dst.0[3] = out_a.min(255) as u8;
                    }
                }
            }
        }
    }
    Some((out, x0, y0))
}

/// Frame-rate code of a PCS (BD: 1 = 24000/1001 … 7 = 60000/1001).
pub fn frame_rate_code(fps: (u32, u32)) -> u8 {
    match fps {
        (24000, 1001) => 1,
        (24, 1) => 2,
        (25, 1) => 3,
        (30000, 1001) => 4,
        (50, 1) => 6,
        _ => 7,
    }
}

/// `.sup` of `pictures` on canvas `(w, h)` for a video of `fps`; picture times snap to video frames.
pub fn build_sup_from_pictures(pictures: &[Picture], canvas_size: (u32, u32), fps: (u32, u32)) -> Vec<u8> {
    let (w, h) = canvas_size;
    let code = frame_rate_code(fps) << 4;
    let frame = |t: f64| ((t * fps.0 as f64 / fps.1 as f64).round() as u64 * fps.1 as u64 * 90_000).div_ceil(fps.0 as u64);
    let norm: Vec<(u32, u32, &Picture)> = pictures
        .iter()
        .filter(|p| p.image.width() > 0 && p.image.height() > 0 && p.x < w && p.y < h)
        .map(|p| {
            let start = frame(p.start.max(MIN_START)) as u32;
            let end = (frame(p.end) as u32).max(start + 1);
            (start, end, p)
        })
        .collect();
    if norm.is_empty() {
        return Vec::new();
    }

    let mut bounds: Vec<u32> = Vec::with_capacity(norm.len() * 2);
    for &(s, e, _) in &norm {
        bounds.push(s);
        bounds.push(e);
    }
    bounds.sort_unstable();
    bounds.dedup();

    let mut intervals: Vec<Interval<'_>> = Vec::new();
    for win in bounds.windows(2) {
        let (t0, t1) = (win[0], win[1]);
        let active: Vec<&Picture> = norm.iter().filter(|&&(s, e, _)| s <= t0 && e >= t1).map(|&(_, _, p)| p).collect();
        if !active.is_empty() {
            intervals.push(Interval { start: t0, end: t1, active });
        }
    }

    let plane = ticks(w as u64 * h as u64, 32_000_000);
    let mut out = Vec::new();
    let mut number = 0u16;
    // objects: (object/window id, forced, x, y), not cropped.
    let mut pcs = |state: u8, objects: &[(u8, bool, u16, u16)]| {
        let mut p = Vec::new();
        p.extend((w as u16).to_be_bytes());
        p.extend((h as u16).to_be_bytes());
        p.extend([code]);
        p.extend(number.to_be_bytes());
        p.extend([state, 0, 0, objects.len() as u8]);
        for &(id, forced, x, y) in objects {
            p.extend([0, id, id, if forced { 0x40 } else { 0 }]);
            p.extend(x.to_be_bytes());
            p.extend(y.to_be_bytes());
        }
        number = number.wrapping_add(1);
        p
    };
    // windows: (x, y, w, h), numbered from 0.
    let wds = |windows: &[Rect]| {
        let mut p = vec![windows.len() as u8];
        for (id, r) in windows.iter().enumerate() {
            p.push(id as u8);
            for v in [r.0, r.1, r.2, r.3] {
                p.extend((v as u16).to_be_bytes());
            }
        }
        p
    };
    let mut prev_end_pts = 0u32;
    let mut next = 0;
    while next < intervals.len() {
        // A run: back-to-back intervals, cleared only after the last one.
        let mut j = next + 1;
        while j < intervals.len() && intervals[j].start == intervals[j - 1].end {
            j += 1;
        }
        let run = &intervals[next..j];
        next = j;
        // Windows of the run's last display set, for its clear set.
        let mut windows: Vec<Rect> = Vec::new();

        if let Some((cut, split)) = split_windows(run, canvas_size) {
            // Lines in two separate rows: one epoch with a window and an object for each, and
            // later sets re-send only the object that changed. A single window would make every
            // change a new epoch that clears and re-decodes both lines (the unchanged one
            // flashes on players while rapid cues change the other).
            let groups: Vec<[Vec<&Picture>; 2]> = run
                .iter()
                .map(|iv| {
                    let mut g: [Vec<&Picture>; 2] = [Vec::new(), Vec::new()];
                    for &p in &iv.active {
                        g[group(p, cut)].push(p);
                    }
                    g
                })
                .collect();
            let same = |a: &[&Picture], b: &[&Picture]| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| std::ptr::eq(*x, *y));
            // Window-sized bitmap of every object that (re)appears.
            let bitmaps: Vec<[Option<image::RgbaImage>; 2]> = groups
                .iter()
                .enumerate()
                .map(|(k, g)| {
                    std::array::from_fn(|s| {
                        let changed = !g[s].is_empty() && (k == 0 || !same(&g[s], &groups[k - 1][s]));
                        changed.then(|| {
                            let r = split[s];
                            let mut img = image::RgbaImage::new(r.2, r.3);
                            for p in &g[s] {
                                image::imageops::overlay(&mut img, &p.image, p.x as i64 - r.0 as i64, p.y as i64 - r.1 as i64);
                            }
                            img
                        })
                    })
                })
                .collect();
            // One palette for the epoch: an unchanged object keeps its indices.
            let palette = shared_palette(bitmaps.iter().flatten().flatten());
            let mut pds = vec![0, 0, 0, 16, 128, 128, 0];
            for (i, c) in palette.iter().enumerate() {
                let [y_c, cr, cb] = rgb_to_ycrcb(c[0], c[1], c[2]);
                pds.extend([(i as u8) + 1, y_c, cr, cb, c[3]]);
            }
            let mut index = PaletteIndex::new(&palette);
            let win = ticks(split.iter().map(|r| r.2 as u64 * r.3 as u64).sum(), 32_000_000);
            let mut version: [Option<u8>; 2] = [None, None];
            for (k, (iv, objs)) in run.iter().zip(&bitmaps).enumerate() {
                let start = iv.start;
                let area: u64 = objs.iter().flatten().map(|o| o.width() as u64 * o.height() as u64).sum();
                let lead = if k == 0 { plane + win } else { win };
                let dts = start.saturating_sub(lead + 1).max(prev_end_pts + 1).min(start - 1);
                let wds_pts = start.saturating_sub(win).max(dts);
                let end_pts = (dts + ticks(area, 16_000_000)).min(start - 1).max(dts);
                // shortcut: pictures of mixed forced state sharing one window count as not forced (as the decoder reads them); different rows keep their own flag.
                let shown: Vec<(u8, bool, u16, u16)> =
                    (0..2).filter(|&s| !groups[k][s].is_empty()).map(|s| (s as u8, groups[k][s].iter().all(|p| p.forced), split[s].0 as u16, split[s].1 as u16)).collect();
                out.extend(segment(start, dts, 0x16, &pcs(if k == 0 { 0x80 } else { 0 }, &shown)));
                out.extend(segment(wds_pts, dts, 0x17, &wds(&split)));
                if k == 0 {
                    out.extend(segment(dts, 0, 0x14, &pds));
                }
                for (s, img) in objs.iter().enumerate() {
                    let Some(img) = img else { continue };
                    let px: Vec<u8> = img.pixels().map(|p| index.of(p.0)).collect();
                    let rle = rle_encode(&px, img.width() as usize, img.height() as usize);
                    let v = version[s].map_or(0, |v| v.wrapping_add(1));
                    version[s] = Some(v);
                    for mut seg in ods_segments(end_pts, dts, &IgObject { id: s as u16, width: img.width() as u16, height: img.height() as u16, rle }) {
                        seg[15] = v; // object_version_number, after the 13-byte header and the id
                        out.extend(seg);
                    }
                }
                out.extend(segment(end_pts, 0, 0x80, &[]));
                prev_end_pts = end_pts;
            }
            windows = split.to_vec();
        } else {
            for iv in run {
                let (img, x, y): (Cow<'_, image::RgbaImage>, u32, u32) = if iv.active.len() == 1 {
                    let p = iv.active[0];
                    (Cow::Borrowed(&p.image), p.x, p.y)
                } else {
                    let Some((img, x, y)) = composite_pictures(&iv.active, canvas_size) else {
                        continue;
                    };
                    (Cow::Owned(img), x, y)
                };
                let start = iv.start;
                let (iw, ih) = (img.width() as usize, img.height() as usize);
                if iw == 0 || ih == 0 {
                    continue;
                }

                // Collect distinct non-transparent colors (up to 254)
                let mut palette_colors: Vec<[u8; 4]> = Vec::new();
                for p in img.pixels() {
                    if p.0[3] > 0 && !palette_colors.contains(&p.0) {
                        palette_colors.push(p.0);
                        if palette_colors.len() >= 254 {
                            break;
                        }
                    }
                }
                // Sort colors by brightness descending so white/bright fill is early
                palette_colors.sort_by_key(|c| std::cmp::Reverse(299 * c[0] as u32 + 587 * c[1] as u32 + 114 * c[2] as u32));

                let px: Vec<u8> = img
                    .pixels()
                    .map(|p| {
                        if p.0[3] == 0 {
                            0
                        } else if let Some(pos) = palette_colors.iter().position(|&c| c == p.0) {
                            (pos as u8) + 1
                        } else {
                            1
                        }
                    })
                    .collect();
                let rle = rle_encode(&px, iw, ih);
                let area = (iw * ih) as u64;
                let (win, obj) = (ticks(area, 32_000_000), ticks(area, 16_000_000));
                let dts = start.saturating_sub(plane + win + 1).max(prev_end_pts + 1).min(start - 1);
                let wds_pts = start.saturating_sub(win).max(dts);
                let end_pts = (dts + obj).min(start - 1);

                let mut pds = vec![0, 0];
                // Index 0: transparent
                pds.extend([0, 16, 128, 128, 0]);
                for (i, c) in palette_colors.iter().enumerate() {
                    let [y_c, cr, cb] = rgb_to_ycrcb(c[0], c[1], c[2]);
                    pds.extend([(i as u8) + 1, y_c, cr, cb, c[3]]);
                }
                // Busy cues (outlines, anti-aliasing, typesetting) easily exceed one 64 KiB segment.
                let ods = ods_segments(end_pts, dts, &IgObject { id: 0, width: iw as u16, height: ih as u16, rle });

                let window = (x, y, iw as u32, ih as u32);
                out.extend(segment(start, dts, 0x16, &pcs(0x80, &[(0, iv.active.iter().all(|p| p.forced), x as u16, y as u16)])));
                out.extend(segment(wds_pts, dts, 0x17, &wds(&[window])));
                out.extend(segment(dts, 0, 0x14, &pds));
                out.extend(ods.concat());
                out.extend(segment(end_pts, 0, 0x80, &[]));
                prev_end_pts = end_pts;
                windows = vec![window];
            }
        }

        // Clear set after the run (a gap or the end follows).
        if windows.is_empty() {
            continue;
        }
        let end = run[run.len() - 1].end;
        let win = ticks(windows.iter().map(|r| r.2 as u64 * r.3 as u64).sum(), 32_000_000);
        let clear_end_pts = end.saturating_sub(90).max(prev_end_pts + 1).min(end);
        let clear_dts = end.saturating_sub(win + 90).max(prev_end_pts + 1).min(clear_end_pts);
        let clear_wds_pts = end.saturating_sub(win).max(clear_dts);
        out.extend(segment(end, clear_dts, 0x16, &pcs(0, &[])));
        out.extend(segment(clear_wds_pts, clear_dts, 0x17, &wds(&windows)));
        out.extend(segment(clear_end_pts, 0, 0x80, &[]));
        prev_end_pts = clear_end_pts;
    }
    out
}

/// Window / object rectangle: x, y, width, height.
type Rect = (u32, u32, u32, u32);

/// 0 for a picture above the row `cut`, 1 for one starting at or below it.
fn group(p: &Picture, cut: u32) -> usize {
    usize::from(p.y >= cut)
}

/// Split of `run` into an upper and a lower window at a row no picture crosses, when lines on
/// both sides are on screen at once: (cut row, [upper, lower]). The lowest such row wins, so the
/// bottom line stands alone also when the changing cues are stacked right above it (not only
/// top vs bottom of the screen). `None` keeps the single-window encoding.
fn split_windows(run: &[Interval<'_>], (cw, ch): (u32, u32)) -> Option<(u32, [Rect; 2])> {
    let mut cuts: Vec<u32> = run.iter().flat_map(|iv| iv.active.iter().map(|p| p.y)).collect();
    cuts.sort_unstable_by(|a, b| b.cmp(a));
    cuts.dedup();
    cuts.into_iter().find_map(|cut| {
        let mut boxes: [Option<(u32, u32, u32, u32)>; 2] = [None, None]; // x0, y0, x1, y1
        let mut both = false;
        for iv in run {
            let mut seen = [false; 2];
            for p in &iv.active {
                if p.y < cut && p.y + p.image.height() > cut {
                    return None;
                }
                let g = group(p, cut);
                seen[g] = true;
                let r = (p.x, p.y, (p.x + p.image.width()).min(cw), (p.y + p.image.height()).min(ch));
                boxes[g] = Some(boxes[g].map_or(r, |b| (b.0.min(r.0), b.1.min(r.1), b.2.max(r.2), b.3.max(r.3))));
            }
            both |= seen[0] && seen[1];
        }
        let (t, b) = (boxes[0]?, boxes[1]?);
        let rect = |r: (u32, u32, u32, u32)| (r.0, r.1, r.2 - r.0, r.3 - r.1);
        (both && t.3 <= b.1 && t.2 > t.0 && b.2 > b.0).then(|| (cut, [rect(t), rect(b)]))
    })
}

/// Up to 254 colours of `images` (the most frequent first chosen), brightest first.
fn shared_palette<'a>(images: impl Iterator<Item = &'a image::RgbaImage>) -> Vec<[u8; 4]> {
    let mut count: std::collections::HashMap<[u8; 4], u64> = Default::default();
    for img in images {
        for p in img.pixels().filter(|p| p.0[3] > 0) {
            *count.entry(p.0).or_default() += 1;
        }
    }
    let mut colors: Vec<([u8; 4], u64)> = count.into_iter().collect();
    colors.sort_by_key(|&(c, n)| (std::cmp::Reverse(n), c));
    let mut palette: Vec<[u8; 4]> = colors.into_iter().take(254).map(|(c, _)| c).collect();
    palette.sort_by_key(|c| (std::cmp::Reverse(299 * c[0] as u32 + 587 * c[1] as u32 + 114 * c[2] as u32), *c));
    palette
}

/// Palette index of a colour: 0 for transparent, else the entry (1-based) of the colour or the
/// nearest one when the palette had no room for it.
struct PaletteIndex<'a> {
    palette: &'a [[u8; 4]],
    cache: std::collections::HashMap<[u8; 4], u8>,
}

impl<'a> PaletteIndex<'a> {
    fn new(palette: &'a [[u8; 4]]) -> Self {
        let cache = palette.iter().enumerate().map(|(i, &c)| (c, i as u8 + 1)).collect();
        Self { palette, cache }
    }

    fn of(&mut self, c: [u8; 4]) -> u8 {
        if c[3] == 0 || self.palette.is_empty() {
            return 0;
        }
        let palette = self.palette;
        *self.cache.entry(c).or_insert_with(|| {
            let d = |p: &[u8; 4]| (0..4).map(|i| (p[i] as i32 - c[i] as i32).pow(2)).sum::<i32>();
            palette.iter().enumerate().min_by_key(|(_, p)| d(p)).map_or(0, |(i, _)| i as u8 + 1)
        })
    }
}

/// `.sup` of `cues` on `canvas` for a video of `fps`; cue times snap to video frames.
pub fn build_sup(cues: &[Cue], canvas: &Canvas, fps: (u32, u32)) -> Vec<u8> {
    // Indexed par_iter keeps cue order on collect.
    let mut pictures: Vec<Picture> = cues
        .par_iter()
        .filter_map(|cue| {
            let (image, x, y) = render_cue_on(canvas, &cue.lines)?;
            Some(Picture { start: cue.start, end: cue.end, forced: false, x, y, image })
        })
        .collect();
    stack_overlapping(&mut pictures, canvas.size.1);
    build_sup_from_pictures(&pictures, canvas.size, fps)
}

/// Moves each cue off the earlier cues it would cover while both are on screen, the way players
/// stack simultaneous lines: away from the edge it is anchored to (up in the lower half, down in
/// the upper half). Every cue is rendered at its own anchor, so two bottom cues at once would
/// otherwise be drawn into the same rows. A cue keeps its place for its whole duration.
fn stack_overlapping(pictures: &mut [Picture], canvas_h: u32) {
    let mut order: Vec<usize> = (0..pictures.len()).collect();
    order.sort_by(|&a, &b| pictures[a].start.total_cmp(&pictures[b].start));
    for (n, &i) in order.iter().enumerate() {
        let (w, h) = pictures[i].image.dimensions();
        let up = pictures[i].y + h / 2 > canvas_h / 2;
        loop {
            let p = &pictures[i];
            let hit = order[..n]
                .iter()
                .map(|&j| &pictures[j])
                .find(|q| q.start < p.end && p.start < q.end && q.x < p.x + w && p.x < q.x + q.image.width() && q.y < p.y + h && p.y < q.y + q.image.height());
            let Some(q) = hit else { break };
            let to = if up { q.y.checked_sub(h) } else { Some(q.y + q.image.height()).filter(|y| y + h <= canvas_h) };
            match to {
                Some(y) => pictures[i].y = y,
                None => break, // no room left on screen: stays where it is
            }
        }
    }
}

/// Number of display sets (END segments) in a `.sup` stream; stops at the first malformed segment.
pub fn display_set_count(sup: &[u8]) -> u64 {
    let (mut pos, mut n) = (0, 0);
    while pos + 13 <= sup.len() && &sup[pos..pos + 2] == b"PG" {
        n += u64::from(sup[pos + 10] == 0x80);
        pos += 13 + u16::from_be_bytes([sup[pos + 11], sup[pos + 12]]) as usize;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `(type, pts, dts, payload)` of every segment.
    pub(crate) fn parse(sup: &[u8]) -> Vec<(u8, u32, u32, Vec<u8>)> {
        let mut v = Vec::new();
        let mut i = 0;
        while i < sup.len() {
            assert_eq!(&sup[i..i + 2], b"PG");
            let n = |at: usize| u32::from_be_bytes(sup[i + at..i + at + 4].try_into().unwrap());
            let len = u16::from_be_bytes([sup[i + 11], sup[i + 12]]) as usize;
            v.push((sup[i + 10], n(2), n(6), sup[i + 13..i + 13 + len].to_vec()));
            i += 13 + len;
        }
        v
    }

    fn cue(start: f64, end: f64, lines: &[&str]) -> Cue {
        Cue { start, end, lines: lines.iter().map(|l| l.to_string()).collect() }
    }

    #[test]
    fn two_sets_per_cue_with_decode_times() {
        let canvas = Canvas::hd(1920, 1080);
        let sup = build_sup(&[cue(0.5, 1.2, &["Hallo Welt"])], &canvas, (24000, 1001));
        let segs = parse(&sup);
        assert_eq!(segs.iter().map(|s| s.0).collect::<Vec<_>>(), vec![0x16, 0x17, 0x14, 0x15, 0x80, 0x16, 0x17, 0x80]);
        let (pcs, wds, pds, ods, end) = (&segs[0], &segs[1], &segs[2], &segs[3], &segs[4]);
        // 0.5 s and 1.2 s snap to frames 12 and 29.
        assert_eq!(pcs.1, 45045);
        assert_eq!(segs[5].1, 108859);
        // Epoch start, one object; the window is cleared before the PCS is shown.
        assert_eq!(pcs.3[7], 0x80);
        assert_eq!(pcs.3[10], 1);
        assert!(wds.1 < pcs.1 && wds.2 == pcs.2);
        // Palette and object are decoded after the plane is cleared: 1920x1080 / 32 MB/s = 5832 ticks.
        assert_eq!(pds.1, pcs.2);
        assert!(pcs.1 - pcs.2 > 5832);
        assert!(ods.1 > pds.1 && end.1 == ods.1);
        // Clear set: normal state, no objects.
        assert_eq!((segs[5].3[7], segs[5].3[10]), (0, 0));
        assert_eq!(segs[7].1, segs[5].1 - 90);
        // Declared ODS length matches its data.
        let o = &ods.3;
        assert_eq!(u32::from_be_bytes([0, o[4], o[5], o[6]]) as usize, o.len() - 7);
        assert_eq!(o[3], 0xC0);
    }

    /// A 400x200 picture of per-pixel noise over 200 colours: about one RLE byte per pixel.
    fn noisy_picture(start: f64, end: f64) -> Picture {
        let mut seed = 1u32;
        let image = image::RgbaImage::from_fn(400, 200, |_, _| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let v = (seed >> 16) % 200;
            image::Rgba([v as u8, 255 - v as u8, 40, 255])
        });
        Picture { start, end, forced: false, x: 100, y: 800, image }
    }

    #[test]
    fn objects_over_64k_are_fragmented_and_round_trip() {
        let pics = [noisy_picture(1.0, 2.0), noisy_picture(3.0, 4.0)];
        let sup = build_sup_from_pictures(&pics, (1920, 1080), (24000, 1001));
        crate::bd_mux::validate_sup(&sup).unwrap();
        let segs = parse(&sup);
        let ods: Vec<_> = segs.iter().filter(|s| s.0 == 0x15).collect();
        assert_eq!(ods.len(), 4, "two fragments per object");
        assert_eq!((ods[0].3[3], ods[1].3[3]), (0x80, 0x40));
        // Every fragment of an object shares the decode stamps.
        assert_eq!((ods[0].1, ods[0].2), (ods[1].1, ods[1].2));
        let decoded = crate::subpic::decode_pgs(&sup).unwrap();
        assert_eq!(decoded.pictures.len(), 2);
        for (d, p) in decoded.pictures.iter().zip(&pics) {
            assert_eq!((d.x, d.y, d.image.dimensions()), (p.x, p.y, p.image.dimensions()));
            // Colours pass through lossy YCrCb, so check the RLE round trip as a consistent colour map.
            let mut map = std::collections::HashMap::new();
            for (a, b) in p.image.pixels().zip(d.image.pixels()) {
                assert_eq!(*map.entry(a.0).or_insert(b.0), b.0);
            }
            assert_eq!(map.len(), 200);
        }
    }

    #[test]
    fn early_cues_start_after_zero_and_text_less_cues_are_skipped() {
        let canvas = Canvas::hd(1280, 720);
        let sup = build_sup(&[cue(0.0, 1.0, &["A"]), cue(2.0, 3.0, &[" "])], &canvas, (60000, 1001));
        let segs = parse(&sup);
        assert_eq!(segs.len(), 8);
        assert!(segs[0].2 > 0 && segs[0].1 > segs[0].2);
        assert_eq!(&segs[0].3[..5], &[0x05, 0x00, 0x02, 0xD0, 0x70]);
    }

    #[test]
    fn simultaneous_cues_at_one_edge_stack_instead_of_overdrawing() {
        let canvas = Canvas::hd(1920, 1080);
        let place = |cues: &[Cue]| {
            let mut p: Vec<Picture> = cues
                .iter()
                .map(|c| {
                    let (image, x, y) = render_cue_on(&canvas, &c.lines).unwrap();
                    Picture { start: c.start, end: c.end, forced: false, x, y, image }
                })
                .collect();
            stack_overlapping(&mut p, 1080);
            p
        };
        // Bottom: B starts while A is up and moves above it; A stays at its anchor.
        let alone = place(&[cue(1.0, 4.0, &["A"])]);
        let p = place(&[cue(1.0, 4.0, &["A"]), cue(2.0, 5.0, &["B"])]);
        assert_eq!(p[0].y, alone[0].y);
        assert_eq!(p[1].y + p[1].image.height(), p[0].y, "B sits right above A");
        // Top: the later cue goes below.
        let p = place(&[cue(1.0, 4.0, &["{\\an8}A"]), cue(2.0, 5.0, &["{\\an8}B"])]);
        assert_eq!(p[1].y, p[0].y + p[0].image.height());
        // Back-to-back cues (end == next start) and top/bottom pairs do not move.
        let p = place(&[cue(1.0, 2.0, &["A"]), cue(2.0, 3.0, &["B"]), cue(1.0, 3.0, &["{\\an8}T"])]);
        assert_eq!((p[0].y, p[1].y), (alone[0].y, alone[0].y));
        // Three at once climb one above the other.
        let p = place(&[cue(1.0, 4.0, &["A"]), cue(1.5, 4.0, &["B"]), cue(2.0, 4.0, &["C"])]);
        assert!(p[2].y + p[2].image.height() <= p[1].y && p[1].y + p[1].image.height() <= p[0].y);
    }

    #[test]
    fn rapid_top_cues_leave_the_bottom_line_untouched() {
        let canvas = Canvas::hd(1920, 1080);
        let mut cues = vec![cue(1.0, 4.0, &["Bottom dialogue"])];
        cues.extend((0..10).map(|i| {
            let s = 1.5 + i as f64 * 0.15;
            cue(s, s + 0.15, &[&format!("{{\\an8}}Rapid {}/10", i + 1)])
        }));
        let sup = build_sup(&cues, &canvas, (24000, 1001));
        crate::bd_mux::validate_sup(&sup).unwrap();
        let segs = parse(&sup);
        // One epoch start; the bottom object (id 1) is decoded once, the top one (id 0) per cue.
        let epochs = segs.iter().filter(|s| s.0 == 0x16 && s.3[7] == 0x80).count();
        let ods = |id: u8| segs.iter().filter(|s| s.0 == 0x15 && s.3[1] == id && s.3[3] & 0x80 != 0).count();
        assert_eq!((epochs, ods(1), ods(0)), (1, 1, 10));
        // Two windows in every set of the epoch; versions of the top object count up.
        assert!(segs.iter().filter(|s| s.0 == 0x17).all(|s| s.3[0] == 2));
        let versions: Vec<u8> = segs.iter().filter(|s| s.0 == 0x15 && s.3[1] == 0 && s.3[3] & 0x80 != 0).map(|s| s.3[2]).collect();
        assert_eq!(versions, (0..10).collect::<Vec<u8>>());
        let mut last = 0;
        for s in &segs {
            let eff = if s.2 == 0 { s.1 } else { s.2 };
            assert!(eff >= last, "decode times must not go back");
            last = eff;
        }
        // Every picture while the rapid cues run still holds the bottom line.
        let decoded = crate::subpic::decode_pgs(&sup).unwrap();
        let during: Vec<_> = decoded.pictures.iter().filter(|p| p.start > 1.45 && p.end < 3.1).collect();
        assert_eq!(during.len(), 10);
        for p in during {
            assert!(p.y < 300 && p.y + p.image.height() > 800, "top and bottom in one picture: y={} h={}", p.y, p.image.height());
        }

        // Rapid cues at the bottom too: stacked right above the steady line, which still gets
        // its own window (the split row follows the stack, not the middle of the screen).
        let mut cues = vec![cue(1.0, 4.0, &["Bottom dialogue"])];
        cues.extend((0..10).map(|i| {
            let s = 1.5 + i as f64 * 0.15;
            cue(s, s + 0.15, &[&format!("Rapid {}/10", i + 1)])
        }));
        let segs = parse(&build_sup(&cues, &canvas, (24000, 1001)));
        let epochs = segs.iter().filter(|s| s.0 == 0x16 && s.3[7] == 0x80).count();
        let ods = |id: u8| segs.iter().filter(|s| s.0 == 0x15 && s.3[1] == id && s.3[3] & 0x80 != 0).count();
        assert_eq!((epochs, ods(1), ods(0)), (1, 1, 10));
    }

    #[test]
    fn overlapping_cues_partition_and_composite_together() {
        let canvas = Canvas::hd(1920, 1080);
        let top = cue(1.0, 4.0, &["{\\an8}Top sign"]);
        let bottom = cue(2.0, 3.0, &["Bottom line"]);
        let sup = build_sup(&[top, bottom], &canvas, (24000, 1001));
        crate::bd_mux::validate_sup(&sup).unwrap();

        // DTS (or PTS when DTS == 0) must be non-decreasing across all segments.
        let segs = parse(&sup);
        let mut last_dts = 0u32;
        for s in &segs {
            let eff_dts = if s.2 == 0 { s.1 } else { s.2 };
            assert!(eff_dts > 0 && eff_dts >= last_dts, "non-monotonic dts: {eff_dts} < {last_dts}");
            last_dts = eff_dts;
        }

        let decoded = crate::subpic::decode_pgs(&sup).unwrap();
        assert_eq!(decoded.pictures.len(), 3, "expected 3 intervals: [1..2, 2..3, 3..4]");
        let (p0, p1, p2) = (&decoded.pictures[0], &decoded.pictures[1], &decoded.pictures[2]);
        assert!((p0.start - 1.0).abs() < 0.05 && (p0.end - 2.0).abs() < 0.05);
        assert!((p1.start - 2.0).abs() < 0.05 && (p1.end - 3.0).abs() < 0.05);
        assert!((p2.start - 3.0).abs() < 0.05 && (p2.end - 4.0).abs() < 0.05);

        // During [2..3], both top and bottom cues are visible in the same composited picture.
        assert!(p0.y < 300 && p0.image.height() < 200);
        assert_eq!((p2.x, p2.y, p2.image.dimensions()), (p0.x, p0.y, p0.image.dimensions()));
        assert!(p1.y <= p0.y && p1.y + p1.image.height() > 700, "composited picture spans top to bottom: y={}, h={}", p1.y, p1.image.height());
        let has_top = p1.image.rows().take(p0.image.height() as usize).any(|mut r| r.any(|px| px.0[3] > 0));
        let has_bottom = p1.image.rows().skip((p1.image.height() / 2) as usize).any(|mut r| r.any(|px| px.0[3] > 0));
        assert!(has_top && has_bottom, "both cues must have visible pixels in the overlap interval");
    }

    #[test]
    fn three_way_overlap_and_adjacent_cues_produce_monotonic_intervals() {
        let canvas = Canvas::hd(1920, 1080);
        let cues = [
            cue(1.0, 3.0, &["{\\an8}One"]),
            cue(1.5, 2.5, &["{\\an5}Two"]),
            cue(2.0, 4.0, &["Three"]),
            cue(4.0, 5.0, &["Four"]),
        ];
        let sup = build_sup(&cues, &canvas, (24000, 1001));
        crate::bd_mux::validate_sup(&sup).unwrap();
        let decoded = crate::subpic::decode_pgs(&sup).unwrap();
        assert_eq!(decoded.pictures.len(), 6);
        for w in decoded.pictures.windows(2) {
            assert!(w[0].end <= w[1].start + 1e-6, "pictures must not overlap: {:?} vs {:?}", (w[0].start, w[0].end), (w[1].start, w[1].end));
        }
    }

    #[test]
    fn identical_timestamps_composite_into_single_epoch() {
        let canvas = Canvas::hd(1920, 1080);
        let cues = [cue(1.0, 2.5, &["{\\an8}Top"]), cue(1.0, 2.5, &["Bottom"])];
        let sup = build_sup(&cues, &canvas, (24000, 1001));
        crate::bd_mux::validate_sup(&sup).unwrap();
        let decoded = crate::subpic::decode_pgs(&sup).unwrap();
        assert_eq!(decoded.pictures.len(), 1);
        assert!(decoded.pictures[0].y < 300 && decoded.pictures[0].y + decoded.pictures[0].image.height() > 700);
    }

    #[test]
    fn off_canvas_adjacent_picture_still_clears_previous_cue() {
        let on_canvas = Picture {
            start: 1.0,
            end: 2.0,
            forced: false,
            x: 100,
            y: 100,
            image: image::RgbaImage::from_pixel(40, 20, image::Rgba([255, 255, 255, 255])),
        };
        let off_canvas = Picture {
            start: 2.0,
            end: 3.0,
            forced: false,
            x: 2000,
            y: 100,
            image: image::RgbaImage::from_pixel(40, 20, image::Rgba([255, 255, 255, 255])),
        };
        let sup = build_sup_from_pictures(&[on_canvas, off_canvas], (1920, 1080), (24000, 1001));
        crate::bd_mux::validate_sup(&sup).unwrap();
        let decoded = crate::subpic::decode_pgs(&sup).unwrap();
        assert_eq!(decoded.pictures.len(), 1);
        assert!((decoded.pictures[0].end - 2.0).abs() < 0.05);
    }

    fn forced_pic(start: f64, end: f64, y: u32, forced: bool) -> Picture {
        let image = image::RgbaImage::from_pixel(300, 60, image::Rgba([255, 255, 255, 255]));
        Picture { start, end, forced, x: 100, y, image }
    }

    #[test]
    fn forced_flag_round_trips() {
        let pics = [forced_pic(1.0, 2.0, 900, true), forced_pic(3.0, 4.0, 900, false), forced_pic(5.0, 6.0, 900, true)];
        let sup = build_sup_from_pictures(&pics, (1920, 1080), (24000, 1001));
        let flags: Vec<bool> = crate::subpic::decode_pgs(&sup).unwrap().pictures.iter().map(|p| p.forced).collect();
        assert_eq!(flags, [true, false, true]);
    }

    #[test]
    fn overlapping_forced_and_regular_pictures_keep_their_own_flags() {
        // Different rows overlap in time: two windows, each object carries its own flag.
        let pics = [forced_pic(1.0, 4.0, 100, true), forced_pic(2.0, 3.0, 900, false)];
        let sup = build_sup_from_pictures(&pics, (1920, 1080), (24000, 1001));
        let flags: Vec<u8> = parse(&sup).iter().filter(|s| s.0 == 0x16).flat_map(|s| s.3[11..].chunks(8).filter(|o| o.len() == 8).map(|o| o[3]).collect::<Vec<_>>()).collect();
        assert!(flags.contains(&0x40) && flags.contains(&0), "{flags:?}");
        let mid = &crate::subpic::decode_pgs(&sup).unwrap().pictures[1];
        assert!(!mid.forced, "mixed composition is not forced");
    }

    #[test]
    fn blank_single_frame_track_is_a_placeholder() {
        let blank = crate::subpic::empty_pgs(1920, 1080, (24000, 1001));
        assert_eq!(display_set_count(&blank), 1);
        assert!(crate::probe::is_placeholder_pgs(Some(display_set_count(&blank)), Some(blank.len() as u64)));

        let cues: Vec<Cue> = (0..3).map(|i| cue(1.0 + i as f64 * 2.0, 2.0 + i as f64 * 2.0, &["Hello"])).collect();
        let real = build_sup(&cues, &Canvas::hd(1920, 1080), (24000, 1001));
        assert_eq!(display_set_count(&real), 6);
        assert!(!crate::probe::is_placeholder_pgs(Some(display_set_count(&real)), None));
        assert!(!crate::probe::is_placeholder_pgs(None, None), "unknown counts never flag a track");
    }
}
