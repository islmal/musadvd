//! Stream inspector based on `ffprobe -v quiet -print_format json -show_format -show_streams
//! -show_chapters`.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::i18n::{tr, UiLang};

#[derive(Debug)]
pub enum ProbeError {
    Io(std::io::Error),
    Failed { path: PathBuf, status: String },
    Json(serde_json::Error),
    NoVideo(PathBuf),
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProbeError::Io(e) => write!(f, "cannot run ffprobe: {e}"),
            ProbeError::Failed { path, status } => write!(f, "ffprobe failed on {}: {status}", path.display()),
            ProbeError::Json(e) => write!(f, "unexpected ffprobe output: {e}"),
            ProbeError::NoVideo(p) => write!(f, "{}: no video stream", p.display()),
        }
    }
}

impl std::error::Error for ProbeError {}

// ---------------------------------------------------------------------------
// Result model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct MediaInfo {
    pub path: PathBuf,
    pub duration_secs: f64,
    pub video: Option<VideoStream>,
    pub audio: Vec<AudioStream>,
    pub subtitles: Vec<SubtitleStream>,
    pub chapters: Vec<Chapter>,
    /// Section of the file that is used (see [`apply_trim`]); `duration_secs` and the chapters
    /// already describe the section.
    pub trim: Option<Trim>,
    /// User-chosen audio track names by ffprobe stream index; they replace the generated label.
    pub audio_names: std::collections::HashMap<u32, String>,
}

/// Used section of a file in seconds of the source.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Trim {
    pub start: f64,
    pub end: f64,
}

/// Pixels cut from the edges of the source picture (user input, source pixels).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Crop {
    pub top: u32,
    pub bottom: u32,
    pub left: u32,
    pub right: u32,
}

/// The remaining picture after a [`Crop`], in source pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct VideoStream {
    /// Absolute stream index in the container (`-map 0:N`).
    pub index: u32,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    /// Display aspect ratio (width / height as shown).
    pub display_aspect: f64,
    pub fps: f64,
    /// `progressive`, `tt`, `bb`, `tb`, `bt` or empty if unknown.
    pub field_order: String,
    /// Picture section to keep (see [`apply_crop`]); `display_aspect` already is the aspect of
    /// that section, `width`/`height` stay those of the source frame.
    pub crop: Option<CropRect>,
    /// PQ (`smpte2084`) or HLG (`arib-std-b67`) transfer: needs tonemapping to SDR.
    pub hdr: bool,
    /// ffprobe `profile` (`High`, `Main`, `High 10`, ...), `level` (41 = 4.1) and `pix_fmt`:
    /// decide whether a Blu-ray title can keep the stream.
    pub profile: Option<String>,
    pub level: Option<i32>,
    pub pix_fmt: String,
    /// Stream bitrate in bit/s, if the container reports one (MKV usually does not).
    pub bit_rate: Option<u32>,
}

impl VideoStream {
    pub fn is_interlaced(&self) -> bool {
        matches!(self.field_order.as_str(), "tt" | "bb" | "tb" | "bt")
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AudioStream {
    pub index: u32,
    pub codec: String,
    pub channels: u32,
    pub channel_layout: String,
    /// ISO 639-2 tag as stored in the file (`ger`, `eng`, ...), if any.
    pub language: Option<String>,
    /// Track name (`title` tag, else `name`) after [`clean_tag`]: junk and names that only repeat the
    /// language are dropped.
    pub title: Option<String>,
    pub default: bool,
    /// Stream bitrate in bit/s as reported by ffprobe, if any.
    pub bit_rate: Option<u32>,
    pub sample_rate: Option<u32>,
    /// ffprobe `profile` (`DTS`, `DTS-HD MA`, `LC`, ...).
    pub profile: Option<String>,
    /// Bit depth of the samples (`bits_per_raw_sample`, else `bits_per_sample`); `None` when unknown.
    pub bits_per_raw_sample: Option<u32>,
    /// Seconds the track starts after the video; 0 unless measured ([`audio_delays`]), since the
    /// stream `start_time` of Matroska reads 0 when the first packet is past the probe window.
    pub delay_secs: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SubtitleKind {
    /// SRT, ASS, WebVTT, mov_text: rendered natively ([`crate::textsub`]).
    Text,
    /// DVD/PGS/DVB bitmaps.
    Bitmap,
}

#[derive(Debug, Clone, Serialize)]
pub struct SubtitleStream {
    pub index: u32,
    pub codec: String,
    pub kind: SubtitleKind,
    pub language: Option<String>,
    /// Like [`AudioStream::title`].
    pub title: Option<String>,
    pub forced: bool,
    /// Bitmap canvas size, if reported.
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// PGS track that looks like a disc's regional placeholder ([`is_placeholder_pgs`]): shown to
    /// the user but not selected automatically.
    pub placeholder: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Chapter {
    pub start_secs: f64,
    pub end_secs: f64,
    pub title: Option<String>,
}

pub fn subtitle_kind(codec: &str) -> SubtitleKind {
    match codec {
        "dvd_subtitle" | "hdmv_pgs_subtitle" | "dvb_subtitle" | "xsub" | "dvb_teletext" => SubtitleKind::Bitmap,
        _ => SubtitleKind::Text,
    }
}

/// Base virtual source index for external subtitle files in [`crate::layout::Action::SetSubtitle`]
/// and [`crate::layout::LayoutTitle::subtitle_sources`]: `EXTERNAL_SUB_SOURCE_BASE + i` addresses
/// the `i`-th selected external subtitle of a title.
pub const EXTERNAL_SUB_SOURCE_BASE: u32 = 10_000;

/// External subtitle file attached to a title (`.srt`, `.ass`, `.ssa`, `.vtt`, `.sub`, or `.sup`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalSubtitle {
    pub path: PathBuf,
    pub language: Option<String>,
    pub title: Option<String>,
    #[serde(default)]
    pub forced: bool,
}

/// Result of probing a standalone external subtitle file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalSubtitleInfo {
    pub path: PathBuf,
    pub codec: String,
    pub kind: String,
    pub language: Option<String>,
    pub language_name: String,
    pub display_label: String,
    pub title: Option<String>,
    pub forced: bool,
    pub supported: bool,
    /// Like [`SubtitleStream::placeholder`].
    #[serde(default)]
    pub placeholder: bool,
}

impl ExternalSubtitleInfo {
    pub fn subtitle_kind(&self) -> SubtitleKind {
        if self.kind == "bitmap" { SubtitleKind::Bitmap } else { SubtitleKind::Text }
    }
}

/// Whether a PGS track with `display_sets` pictures and `bytes` of data is a placeholder: commercial
/// Blu-rays carry dummy tracks (a single blank bitmap, 2–3 KB) so every regional playlist has the
/// same track list. Unknown counts never flag a track.
pub fn is_placeholder_pgs(display_sets: Option<u64>, bytes: Option<u64>) -> bool {
    display_sets.is_some_and(|n| n <= 2) || bytes.is_some_and(|b| b < 10 * 1024)
}

// ---------------------------------------------------------------------------
// ffprobe JSON
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RawProbe {
    #[serde(default)]
    streams: Vec<RawStream>,
    #[serde(default)]
    chapters: Vec<RawChapter>,
    format: Option<RawFormat>,
}

#[derive(Deserialize, Default)]
struct RawFormat {
    duration: Option<String>,
}

#[derive(Deserialize, Default)]
struct RawTags {
    language: Option<String>,
    title: Option<String>,
    name: Option<String>,
    /// Everything else, e.g. mkvmerge/MakeMKV statistics tags (`NUMBER_OF_FRAMES`, `NUMBER_OF_BYTES-eng`).
    #[serde(flatten)]
    other: std::collections::HashMap<String, serde_json::Value>,
}

impl RawTags {
    /// Numeric tag `name`, also under its language-suffixed spelling (`name-eng`).
    fn stat(&self, name: &str) -> Option<u64> {
        self.other.iter().find_map(|(k, v)| {
            let base = k.split_once('-').map_or(k.as_str(), |(b, _)| b);
            if !base.eq_ignore_ascii_case(name) {
                return None;
            }
            match v {
                serde_json::Value::String(t) => t.trim().parse().ok(),
                v => v.as_u64(),
            }
        })
    }
}

#[derive(Deserialize, Default)]
struct RawDisposition {
    #[serde(default)]
    default: u8,
    #[serde(default)]
    forced: u8,
}

#[derive(Deserialize)]
struct RawStream {
    index: u32,
    codec_type: Option<String>,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    sample_aspect_ratio: Option<String>,
    display_aspect_ratio: Option<String>,
    r_frame_rate: Option<String>,
    avg_frame_rate: Option<String>,
    field_order: Option<String>,
    color_transfer: Option<String>,
    channels: Option<u32>,
    channel_layout: Option<String>,
    duration: Option<String>,
    bit_rate: Option<String>,
    sample_rate: Option<String>,
    profile: Option<String>,
    /// ffprobe prints this as a string, some builds as a number.
    bits_per_raw_sample: Option<serde_json::Value>,
    bits_per_sample: Option<serde_json::Value>,
    level: Option<i32>,
    pix_fmt: Option<String>,
    #[serde(default)]
    tags: RawTags,
    #[serde(default)]
    disposition: RawDisposition,
}

#[derive(Deserialize)]
struct RawChapter {
    start_time: Option<String>,
    end_time: Option<String>,
    #[serde(default)]
    tags: RawTags,
}

/// Parses `a:b` or `a/b` ratios; `None` for `0:1`, `N/A` etc.
fn ratio(s: Option<&str>) -> Option<f64> {
    let s = s?;
    let (a, b) = s.split_once(':').or_else(|| s.split_once('/'))?;
    let (a, b): (f64, f64) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
    (a > 0.0 && b > 0.0).then_some(a / b)
}

fn secs(s: Option<&str>) -> Option<f64> {
    s?.trim().parse().ok().filter(|v: &f64| v.is_finite())
}

fn tag(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty() && s != "und")
}

/// The first usable track name of `title` / `name`: no junk (empty, digits only, MP4 handler names,
/// overlong) and nothing that only repeats the language (code, German or English name), so labels never
/// read "Spanisch - Spanish".
fn clean_tag(tags: &RawTags, language: Option<&str>) -> Option<String> {
    let lang = language.and_then(lookup);
    [&tags.title, &tags.name].into_iter().flatten().map(|t| t.trim()).find_map(|t| {
        let l = t.to_lowercase();
        let junk = t.is_empty()
            || t.chars().count() > 60
            || t.chars().all(|c| c.is_ascii_digit())
            || l.ends_with("handler")
            || language.is_some_and(|code| l == code.to_lowercase())
            || lang.is_some_and(|&(b, term, one, de, en)| [b, term, one, de, en].iter().any(|n| l == n.to_lowercase()));
        (!junk).then(|| t.to_string())
    })
}

/// Builds a [`MediaInfo`] from ffprobe's JSON output.
pub fn parse_ffprobe_json(path: &Path, json: &str) -> Result<MediaInfo, ProbeError> {
    let raw: RawProbe = serde_json::from_str(json).map_err(ProbeError::Json)?;
    let mut info = MediaInfo {
        path: path.to_path_buf(),
        duration_secs: raw.format.as_ref().and_then(|f| secs(f.duration.as_deref())).unwrap_or(0.0),
        video: None,
        audio: Vec::new(),
        subtitles: Vec::new(),
        chapters: Vec::new(),
        trim: None,
        audio_names: Default::default(),
    };

    for s in raw.streams {
        let codec = s.codec_name.clone().unwrap_or_default();
        match s.codec_type.as_deref() {
            Some("video") if info.video.is_none() && codec != "mjpeg" && codec != "png" => {
                let (w, h) = (s.width.unwrap_or(0), s.height.unwrap_or(0));
                let sar = ratio(s.sample_aspect_ratio.as_deref()).unwrap_or(1.0);
                let dar = ratio(s.display_aspect_ratio.as_deref())
                    .unwrap_or(if h > 0 { w as f64 * sar / h as f64 } else { 16.0 / 9.0 });
                let fps = ratio(s.avg_frame_rate.as_deref())
                    .or_else(|| ratio(s.r_frame_rate.as_deref()))
                    .unwrap_or(25.0);
                if info.duration_secs <= 0.0 {
                    info.duration_secs = secs(s.duration.as_deref()).unwrap_or(0.0);
                }
                info.video = Some(VideoStream {
                    index: s.index,
                    codec,
                    width: w,
                    height: h,
                    display_aspect: dar,
                    fps,
                    field_order: s.field_order.unwrap_or_default(),
                    crop: None,
                    hdr: matches!(s.color_transfer.as_deref(), Some("smpte2084" | "arib-std-b67")),
                    profile: s.profile.clone().filter(|p| !p.is_empty()),
                    level: s.level.filter(|l| *l > 0),
                    pix_fmt: s.pix_fmt.clone().unwrap_or_default(),
                    bit_rate: s.bit_rate.as_deref().and_then(|b| b.trim().parse().ok()),
                });
            }
            Some("audio") => info.audio.push(AudioStream {
                index: s.index,
                codec,
                channels: s.channels.unwrap_or(2),
                channel_layout: s.channel_layout.unwrap_or_default(),
                title: clean_tag(&s.tags, tag(s.tags.language.clone()).as_deref()),
                language: tag(s.tags.language),
                default: s.disposition.default == 1,
                bit_rate: s.bit_rate.as_deref().and_then(|b| b.trim().parse().ok()),
                sample_rate: s.sample_rate.as_deref().and_then(|b| b.trim().parse().ok()),
                bits_per_raw_sample: [&s.bits_per_raw_sample, &s.bits_per_sample].into_iter().find_map(|v| match v.as_ref()? {
                    serde_json::Value::String(t) => t.trim().parse().ok().filter(|b| *b > 0),
                    serde_json::Value::Number(n) => n.as_u64().map(|b| b as u32).filter(|b| *b > 0),
                    _ => None,
                }),
                profile: s.profile.filter(|p| !p.is_empty()),
                delay_secs: 0.0,
            }),
            Some("subtitle") => info.subtitles.push(SubtitleStream {
                index: s.index,
                kind: subtitle_kind(&codec),
                // shortcut: only Matroska statistics tags are read (free); untagged m2ts/ts sources
                // would need a full demux per probe, add one if placeholders there become a problem.
                placeholder: codec == "hdmv_pgs_subtitle"
                    && is_placeholder_pgs(s.tags.stat("NUMBER_OF_FRAMES"), s.tags.stat("NUMBER_OF_BYTES")),
                title: clean_tag(&s.tags, tag(s.tags.language.clone()).as_deref()),
                language: tag(s.tags.language),
                forced: s.disposition.forced == 1,
                width: s.width.filter(|w| *w > 0),
                height: s.height.filter(|h| *h > 0),
                codec,
            }),
            _ => {}
        }
    }

    info.chapters = raw
        .chapters
        .into_iter()
        .filter_map(|c| {
            Some(Chapter {
                start_secs: secs(c.start_time.as_deref())?,
                end_secs: secs(c.end_time.as_deref()).unwrap_or(info.duration_secs),
                title: tag(c.tags.title),
            })
        })
        .collect();
    info.chapters.sort_by(|a, b| a.start_secs.total_cmp(&b.start_secs));
    Ok(info)
}

impl MediaInfo {
    /// Input arguments of every ffmpeg run that reads the video: the used section as input
    /// options (timestamps then start at 0), then `-i path`.
    pub fn input_args(&self) -> Vec<OsString> {
        let mut a: Vec<OsString> = Vec::new();
        if let Some(t) = self.trim {
            a.extend(["-ss".into(), format!("{:.3}", t.start).into(), "-to".into(), format!("{:.3}", t.end).into()]);
        }
        a.extend(["-i".into(), self.path.clone().into_os_string()]);
        a
    }

    /// Start of the used section in the source file (0 without trim).
    pub fn trim_start(&self) -> f64 {
        self.trim.map_or(0.0, |t| t.start)
    }
}

/// Shortest section that makes sense.
pub const MIN_TRIM_SECS: f64 = 1.0;

/// Limits `info` to `start`..`end` seconds of the source (`None` = file start / end): checks the
/// range, sets `duration_secs`, clips and shifts the chapters. A range covering the whole file
/// changes nothing.
pub fn apply_trim(info: &mut MediaInfo, start: Option<f64>, end: Option<f64>) -> Result<(), String> {
    if start.is_none() && end.is_none() {
        return Ok(());
    }
    let full = info.duration_secs;
    let (s, e) = (start.unwrap_or(0.0), end.unwrap_or(full));
    if !s.is_finite() || !e.is_finite() || s < 0.0 || e > full + 0.5 || s >= e {
        return Err(format!("Trim: start ({s:.1} s) and end ({e:.1} s) must lie within the runtime ({full:.1} s), start before end"));
    }
    let e = e.min(full);
    if e - s < MIN_TRIM_SECS {
        return Err(format!("Trim: the section is {:.1} s long, at least {MIN_TRIM_SECS:.0} s are required", e - s));
    }
    if s < 0.001 && e > full - 0.001 {
        return Ok(());
    }
    info.trim = Some(Trim { start: s, end: e });
    info.duration_secs = e - s;
    info.chapters = std::mem::take(&mut info.chapters)
        .into_iter()
        .filter(|c| c.end_secs > s && c.start_secs < e)
        .map(|c| Chapter { start_secs: (c.start_secs - s).max(0.0), end_secs: c.end_secs.min(e) - s, title: c.title })
        .collect();
    Ok(())
}

/// Smallest picture that is left after a crop.
pub const MIN_CROP_SIZE: u32 = 64;

/// Makes the video of `info` show only the picture inside `crop`: edges are rounded down to even
/// values (multiples of 4 vertically for interlaced sources, whose fields must stay intact), the
/// display aspect becomes that of the section. An all-zero crop changes nothing.
pub fn apply_crop(info: &mut MediaInfo, crop: Crop) -> Result<(), String> {
    if crop == Crop::default() {
        return Ok(());
    }
    let Some(v) = info.video.as_mut() else { return Err("Crop: the file has no video stream".into()) };
    let step_y = if v.is_interlaced() { 4 } else { 2 };
    let down = |x: u32, step: u32| x / step * step;
    let (left, right) = (down(crop.left, 2), down(crop.right, 2));
    let (top, bottom) = (down(crop.top, step_y), down(crop.bottom, step_y));
    let w = v.width.saturating_sub(left + right);
    let h = v.height.saturating_sub(top + bottom);
    if left + right >= v.width || top + bottom >= v.height || w < MIN_CROP_SIZE || h < MIN_CROP_SIZE {
        return Err(format!(
            "Crop: of {}×{} pixels only {w}×{h} remain (at least {MIN_CROP_SIZE}×{MIN_CROP_SIZE})",
            v.width, v.height
        ));
    }
    v.display_aspect *= (w as f64 / v.width as f64) / (h as f64 / v.height as f64);
    v.crop = Some(CropRect { x: left, y: top, w, h });
    Ok(())
}

/// Runs ffprobe on `path`.
pub async fn probe(ffprobe: &Path, path: &Path) -> Result<MediaInfo, ProbeError> {
    let out = crate::tools::tool_command(ffprobe, crate::tools::ProcessPriority::Normal)
        .args(["-v", "quiet", "-print_format", "json", "-show_format", "-show_streams", "-show_chapters"])
        .arg(path)
        .output()
        .await
        .map_err(ProbeError::Io)?;
    if !out.status.success() {
        return Err(ProbeError::Failed { path: path.to_path_buf(), status: out.status.to_string() });
    }
    let info = parse_ffprobe_json(path, &String::from_utf8_lossy(&out.stdout))?;
    if info.video.is_none() {
        return Err(ProbeError::NoVideo(path.to_path_buf()));
    }
    Ok(info)
}

/// Probes all inputs concurrently (at most `limit` at once) and runs [`measure_dtshd_ma`] (and,
/// with `delays`, [`audio_delays`]) inside each task, so the extra demuxes overlap too. `measure(i, info)` returns the
/// indices into `info.audio` of input `i` to measure (empty: none). Results are in input order so
/// the caller reports the first failing input; dropping the returned future aborts the probes.
pub async fn probe_all_with(
    ffprobe: &Path,
    inputs: &[PathBuf],
    limit: usize,
    measure: impl Fn(usize, &MediaInfo) -> Vec<usize> + Send + Sync + 'static,
    delays: bool,
) -> Result<Vec<Result<MediaInfo, ProbeError>>, tokio::task::JoinError> {
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(limit.max(1)));
    let measure = std::sync::Arc::new(measure);
    let mut set = tokio::task::JoinSet::new();
    for (i, input) in inputs.iter().enumerate() {
        let (sem, ffprobe, input, measure) = (sem.clone(), ffprobe.to_path_buf(), input.clone(), measure.clone());
        set.spawn(async move {
            let _permit = sem.acquire_owned().await.expect("semaphore is never closed");
            let mut r = probe(&ffprobe, &input).await;
            if let Ok(info) = &mut r {
                let only = measure(i, info);
                if !only.is_empty() {
                    measure_dtshd_ma(&ffprobe, info, Some(&only)).await;
                }
                if delays {
                    audio_delays(&ffprobe, info).await;
                }
            }
            (i, r)
        });
    }
    let mut results: Vec<Option<_>> = inputs.iter().map(|_| None).collect();
    while let Some(joined) = set.join_next().await {
        let (i, r) = joined?;
        results[i] = Some(r);
    }
    Ok(results.into_iter().map(|r| r.expect("every input was probed")).collect())
}

pub async fn probe_duration(ffprobe: &Path, path: &Path) -> Result<f64, ProbeError> {
    let out = crate::tools::tool_command(ffprobe, crate::tools::ProcessPriority::Normal)
        .args(["-v", "quiet", "-show_entries", "format=duration", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .await
        .map_err(ProbeError::Io)?;
    if !out.status.success() {
        return Err(ProbeError::Failed { path: path.to_path_buf(), status: out.status.to_string() });
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(0.0))
}

/// Replaces the bit rate of DTS-HD MA tracks of `info` with the measured one: ffprobe reports the
/// lossy core's rate, the disc budget needs the real one. Measuring demuxes the whole file, so
/// callers do it only for tracks they use: `only` are indices into `info.audio`, or all tracks
/// when `only` is `None`. Call before trimming (the measurement divides by the full duration).
pub async fn measure_dtshd_ma(ffprobe: &Path, info: &mut MediaInfo, only: Option<&[usize]>) {
    let duration = info.duration_secs;
    let path = info.path.clone();
    for (i, a) in info.audio.iter_mut().enumerate() {
        // TrueHD: ffprobe reports no rate at all.
        let is_ma = a.codec == "truehd" || a.codec == "dts" && a.profile.as_deref().is_some_and(|p| p.contains("MA"));
        if is_ma && only.is_none_or(|o| o.contains(&i)) {
            if let Some(bps) = measure_audio_bps(ffprobe, &path, a.index, duration).await {
                a.bit_rate = Some(bps);
            }
        }
    }
}

/// Sets `delay_secs` of every audio track of `info` from the first packet of each stream (the
/// stream `start_time` is unreliable, see [`AudioStream::delay_secs`]). One ffprobe per stream that
/// demuxes only up to that packet; delays stay 0 when a lookup fails.
pub async fn audio_delays(ffprobe: &Path, info: &mut MediaInfo) {
    let Some(video) = info.video.as_ref().map(|v| v.index) else { return };
    if info.audio.is_empty() {
        return;
    }
    let Some(video_start) = first_pts(ffprobe, &info.path, video).await else { return };
    let path = info.path.clone();
    for a in &mut info.audio {
        if let Some(t) = first_pts(ffprobe, &path, a.index).await {
            a.delay_secs = (t - video_start).max(0.0);
        }
    }
}

/// Timestamp of the first packet of stream `index`.
async fn first_pts(ffprobe: &Path, path: &Path, index: u32) -> Option<f64> {
    let out = crate::tools::tool_command(ffprobe, crate::tools::ProcessPriority::Normal)
        .args(["-v", "quiet", "-select_streams", &index.to_string(), "-show_entries", "packet=pts_time", "-read_intervals", "%+#1", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .await
        .ok()?;
    out.status.success().then(|| parse_first_pts(&String::from_utf8_lossy(&out.stdout))).flatten()
}

/// First number of `pts_time` CSV output (`N/A` and blank lines skipped).
fn parse_first_pts(csv: &str) -> Option<f64> {
    csv.lines().find_map(|l| l.trim().trim_end_matches(',').parse::<f64>().ok().filter(|t| t.is_finite()))
}

/// Whether `source_video_kbps` falls back to the file size minus every audio track's rate (the
/// video stream reports none, or the MPEG-2 VBR sentinel), which needs the real rate of all tracks.
pub fn video_rate_needs_all_audio(info: &MediaInfo) -> bool {
    info.video.as_ref().is_none_or(|v| v.bit_rate.is_none_or(|b| v.codec == "mpeg2video" && b >= 104_857_200))
}

/// Average bit/s of audio stream `index` from the sizes of its packets (demuxes the whole file,
/// no decoding); `None` if ffprobe fails or the file has no usable duration.
async fn measure_audio_bps(ffprobe: &Path, path: &Path, index: u32, duration_secs: f64) -> Option<u32> {
    if duration_secs <= 0.0 {
        return None;
    }
    let out = crate::tools::tool_command(ffprobe, crate::tools::ProcessPriority::Normal)
        .args(["-v", "quiet", "-select_streams", &index.to_string(), "-show_entries", "packet=size", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .await
        .ok()?;
    out.status.success().then(|| packet_bps(&String::from_utf8_lossy(&out.stdout), duration_secs)).flatten()
}

/// Bit/s of `duration_secs` of packets from `ffprobe -show_entries packet=size -of csv=p=0` output.
fn packet_bps(csv: &str, duration_secs: f64) -> Option<u32> {
    let bytes: u64 = csv.lines().filter_map(|l| l.trim().trim_end_matches(',').parse::<u64>().ok()).sum();
    (bytes > 0).then(|| (bytes as f64 * 8.0 / duration_secs).round() as u32)
}

// ---------------------------------------------------------------------------
// Scene-change chapter detection
// ---------------------------------------------------------------------------

/// Default FFmpeg `scene` filter threshold (`gt(scene, threshold)`).
pub const DEFAULT_SCENE_THRESHOLD: f64 = 0.35;
/// Default minimum gap in seconds between detected chapter cuts (and from trim start).
pub const MIN_SCENE_GAP_SECS: f64 = 15.0;

/// Extracts finite non-negative `pts_time` values from FFmpeg `showinfo` log lines and shifts
/// each timestamp by `offset_secs`.
pub fn parse_scene_timestamps(log: &str, offset_secs: f64) -> Vec<f64> {
    log.lines()
        .filter(|line| line.contains("showinfo"))
        .filter_map(|line| {
            let (_, rest) = line.split_once("pts_time:")?;
            let token = rest.split_whitespace().next()?;
            let ts: f64 = token.parse().ok()?;
            (ts.is_finite() && ts >= 0.0).then_some(ts + offset_secs)
        })
        .collect()
}

/// Sorts raw scene-change timestamps, enforces `min_gap_secs` from `trim_start` and between
/// consecutive chapters as well as a 1 s end margin (`[trim_start + min_gap_secs, trim_end - 1.0]`),
/// rounds kept timestamps to 0.1 s, and caps at `MAX_CHAPTERS - 1` cuts (leaving slot 1 for start).
pub fn filter_scene_chapters(raw_secs: &[f64], trim_start: f64, trim_end: f64, min_gap_secs: f64) -> Vec<f64> {
    let mut sorted: Vec<f64> = raw_secs.iter().copied().filter(|t| t.is_finite()).collect();
    sorted.sort_by(f64::total_cmp);

    let min_t = trim_start + min_gap_secs;
    let max_t = trim_end - 1.0;
    let max_cuts = crate::author::MAX_CHAPTERS.saturating_sub(1);
    let mut last = trim_start;
    let mut out = Vec::new();
    for t in sorted {
        if t < min_t || t > max_t {
            continue;
        }
        if t - last >= min_gap_secs {
            out.push((t * 10.0).round() / 10.0);
            last = t;
            if out.len() >= max_cuts {
                break;
            }
        }
    }
    out
}

/// Runs FFmpeg `select='gt(scene,<threshold>)',showinfo` on `path` (optionally trimmed to
/// `start_secs..end_secs` within `duration_secs`) and returns filtered chapter cut timestamps in
/// source seconds.
pub fn detect_scene_chapters(
    ffmpeg: &Path,
    path: &Path,
    start_secs: Option<f64>,
    end_secs: Option<f64>,
    duration_secs: f64,
    threshold: f64,
    min_gap_secs: f64,
) -> Result<Vec<f64>, String> {
    let dur = duration_secs.max(0.0);
    let trim_start = start_secs.filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(0.0).min(dur);
    let trim_end = end_secs.filter(|v| v.is_finite() && *v > trim_start).unwrap_or(dur).min(dur);
    if !min_gap_secs.is_finite() || trim_end <= trim_start || trim_end - trim_start < min_gap_secs {
        return Ok(Vec::new());
    }
    if !threshold.is_finite() {
        return Err("Invalid scene detection threshold".to_string());
    }

    let mut cmd = crate::tools::blocking_tool_command(ffmpeg);
    cmd.args(["-hide_banner", "-nostdin"]);
    let offset = if trim_start > 0.001 {
        cmd.args(["-ss", &format!("{trim_start:.3}")]);
        trim_start
    } else {
        0.0
    };
    if trim_end < duration_secs - 0.001 {
        cmd.args(["-to", &format!("{trim_end:.3}")]);
    }
    cmd.arg("-i").arg(path).args([
        "-map",
        "0:v:0",
        "-an",
        "-sn",
        "-dn",
        "-vf",
        &format!("select='gt(scene,{threshold})',showinfo"),
        "-f",
        "null",
        "-",
    ]);

    let out = cmd
        .output()
        .map_err(|e| format!("cannot run ffmpeg for scene detection: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(8).collect();
        let detail: String = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
        return Err(if detail.is_empty() {
            format!("ffmpeg scene detection failed on {} ({})", path.display(), out.status)
        } else {
            format!("ffmpeg scene detection failed on {} ({}):\n{detail}", path.display(), out.status)
        });
    }

    let stderr = String::from_utf8_lossy(&out.stderr);
    let raw = parse_scene_timestamps(&stderr, offset);
    Ok(filter_scene_chapters(&raw, trim_start, trim_end, min_gap_secs))
}

// ---------------------------------------------------------------------------
// Languages
// ---------------------------------------------------------------------------

/// (ISO 639-2/B, ISO 639-2/T, ISO 639-1, German name, English name)
const LANGUAGES: &[(&str, &str, &str, &str, &str)] = &[
    ("ger", "deu", "de", "Deutsch", "German"),
    ("eng", "eng", "en", "Englisch", "English"),
    ("fre", "fra", "fr", "Französisch", "French"),
    ("spa", "spa", "es", "Spanisch", "Spanish"),
    ("ita", "ita", "it", "Italienisch", "Italian"),
    ("dut", "nld", "nl", "Niederländisch", "Dutch"),
    ("por", "por", "pt", "Portugiesisch", "Portuguese"),
    ("pol", "pol", "pl", "Polnisch", "Polish"),
    ("rus", "rus", "ru", "Russisch", "Russian"),
    ("tur", "tur", "tr", "Türkisch", "Turkish"),
    ("cze", "ces", "cs", "Tschechisch", "Czech"),
    ("slo", "slk", "sk", "Slowakisch", "Slovak"),
    ("hun", "hun", "hu", "Ungarisch", "Hungarian"),
    ("swe", "swe", "sv", "Schwedisch", "Swedish"),
    ("dan", "dan", "da", "Dänisch", "Danish"),
    ("nor", "nor", "no", "Norwegisch", "Norwegian"),
    ("fin", "fin", "fi", "Finnisch", "Finnish"),
    ("gre", "ell", "el", "Griechisch", "Greek"),
    ("jpn", "jpn", "ja", "Japanisch", "Japanese"),
    ("chi", "zho", "zh", "Chinesisch", "Chinese"),
    ("kor", "kor", "ko", "Koreanisch", "Korean"),
    ("ara", "ara", "ar", "Arabisch", "Arabic"),
    ("heb", "heb", "he", "Hebräisch", "Hebrew"),
    ("hin", "hin", "hi", "Hindi", "Hindi"),
    ("ukr", "ukr", "uk", "Ukrainisch", "Ukrainian"),
    ("rum", "ron", "ro", "Rumänisch", "Romanian"),
    ("bul", "bul", "bg", "Bulgarisch", "Bulgarian"),
    ("hrv", "hrv", "hr", "Kroatisch", "Croatian"),
    ("srp", "srp", "sr", "Serbisch", "Serbian"),
    ("tha", "tha", "th", "Thai", "Thai"),
    ("vie", "vie", "vi", "Vietnamesisch", "Vietnamese"),
];

fn lookup(tag: &str) -> Option<&'static (&'static str, &'static str, &'static str, &'static str, &'static str)> {
    let t = tag.trim().to_ascii_lowercase();
    LANGUAGES.iter().find(|(b, term, one, ..)| *b == t || *term == t || *one == t)
}

/// ISO 639-1 code for the DVD (`ger` -> `de`), `None` if unknown.
pub fn iso639_1(tag: &str) -> Option<&'static str> {
    lookup(tag).map(|l| l.2)
}

/// Human readable language name in the UI language, falling back to the tag itself.
pub fn language_name(tag: Option<&str>, ui: UiLang) -> String {
    match tag {
        Some(t) => lookup(t).map_or_else(
            || t.to_string(),
            |l| crate::i18n::tr_key(ui, &format!("lang.{}", l.2)).unwrap_or_else(|| l.4.to_string()),
        ),
        None => tr(ui, "unknown").to_string(),
    }
}

/// How audio/subtitle tracks are named in the GUI and on menu buttons (setting `track_label_mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrackLabelMode {
    /// "Tonspur 1", "Untertitel 2".
    Generic,
    /// "Spanisch".
    LanguageOnly,
    /// "Spanisch - Latino", else "Spanisch (2)" for duplicates, else "Spanisch".
    #[default]
    SmartMetadata,
}

impl TrackLabelMode {
    /// `generic` / `language`; anything else is the default.
    pub fn from_setting(s: &str) -> Self {
        match s {
            "generic" => TrackLabelMode::Generic,
            "language" => TrackLabelMode::LanguageOnly,
            _ => TrackLabelMode::SmartMetadata,
        }
    }
}

/// One label per track, numbered over all tracks of the file (not the selection), so the GUI and the
/// disc menus always show the same name for a stream.
fn track_labels<'a>(tracks: impl Iterator<Item = (Option<&'a str>, Option<&'a str>)>, generic: &str, mode: TrackLabelMode, ui: UiLang) -> Vec<String> {
    let named: Vec<(String, Option<&str>)> = tracks.map(|(lang, title)| (language_name(lang, ui), title)).collect();
    named
        .iter()
        .enumerate()
        .map(|(i, (lang, title))| match (mode, title) {
            (TrackLabelMode::Generic, _) => format!("{generic} {}", i + 1),
            (TrackLabelMode::LanguageOnly, _) => lang.clone(),
            (TrackLabelMode::SmartMetadata, Some(t)) => format!("{lang} - {t}"),
            (TrackLabelMode::SmartMetadata, None) => {
                let same = named.iter().filter(|(l, _)| l == lang).count();
                let k = named[..=i].iter().filter(|(l, _)| l == lang).count();
                if same > 1 { format!("{lang} ({k})") } else { lang.clone() }
            }
        })
        .collect()
}

/// Labels of `info.audio`, without the channel suffix (see [`with_layout`]).
pub fn audio_labels(info: &MediaInfo, mode: TrackLabelMode, ui: UiLang) -> Vec<String> {
    let generated = track_labels(info.audio.iter().map(|a| (a.language.as_deref(), a.title.as_deref())), &tr(ui, "audio_track"), mode, ui);
    generated
        .into_iter()
        .zip(&info.audio)
        .map(|(l, a)| info.audio_names.get(&a.index).map_or(l, |n| n.clone()))
        .collect()
}

/// Labels of `info.subtitles`, forced tracks marked.
pub fn subtitle_labels(info: &MediaInfo, mode: TrackLabelMode, ui: UiLang) -> Vec<String> {
    all_subtitle_labels(info, &[], mode, ui)
}

/// Labels of `info.subtitles` followed by `external`, numbered across all subtitle tracks of the
/// title so embedded and external labels never collide on disc menus.
pub fn all_subtitle_labels(info: &MediaInfo, external: &[ExternalSubtitle], mode: TrackLabelMode, ui: UiLang) -> Vec<String> {
    let entries = info
        .subtitles
        .iter()
        .map(|s| (s.language.as_deref(), s.title.as_deref(), s.forced))
        .chain(external.iter().map(|e| (e.language.as_deref(), e.title.as_deref(), e.forced)));
    let items: Vec<(Option<&str>, Option<&str>, bool)> = entries.collect();
    track_labels(items.iter().map(|&(l, t, _)| (l, t)), &tr(ui, "subtitle"), mode, ui)
        .into_iter()
        .zip(items)
        .map(|(l, (_, _, forced))| if forced { format!("{l} (forced)") } else { l })
        .collect()
}

fn match_iso639_2_token(token: &str) -> Option<String> {
    if let Some(&(b, term, ..)) = lookup(token) {
        return Some(if token == term { term.to_string() } else { b.to_string() });
    }
    if let Some((prefix, suffix)) = token.split_once(['-', '_']) {
        if !suffix.is_empty() && suffix.len() <= 4 && suffix.bytes().all(|b| b.is_ascii_alphanumeric()) {
            if let Some(&(b, term, ..)) = lookup(prefix) {
                return Some(if prefix == term { term.to_string() } else { b.to_string() });
            }
        }
    }
    None
}

fn guess_subtitle_metadata(path: &Path) -> (Option<String>, Option<String>, bool) {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let parts: Vec<&str> = stem.split('.').collect();
    let stop_at = if parts.len() > 1 { 1 } else { 0 };
    let mut language: Option<String> = None;
    let mut title: Option<String> = None;
    let mut forced = false;

    for &seg in parts[stop_at..].iter().rev() {
        let lower = seg.trim().to_ascii_lowercase();
        if lower.is_empty() {
            continue;
        }
        if lower == "forced" {
            forced = true;
            continue;
        }
        if matches!(lower.as_str(), "sdh" | "cc" | "hi") && title.is_none() {
            title = Some(lower.to_ascii_uppercase());
            continue;
        }
        if language.is_none() {
            if let Some(code) = match_iso639_2_token(&lower) {
                language = Some(code);
                continue;
            }
        }
        break;
    }

    (language, title, forced)
}

/// Probes a standalone external subtitle file (`.srt`, `.ass`, `.ssa`, `.vtt`, `.sub`, `.sup`),
/// checking path safety, guessing language/forced metadata from the filename suffix, and
/// formatting `display_label` using `TrackLabelMode::SmartMetadata` and `UiLang::EN`.
pub fn probe_external_subtitle(path: &Path) -> Result<ExternalSubtitleInfo, String> {
    probe_external_subtitle_with_ui(path, TrackLabelMode::SmartMetadata, UiLang::EN)
}

pub(crate) fn validate_input_file_path(path: &Path, label: &str) -> Result<std::fs::Metadata, String> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() {
        return Err(format!("{label} path is empty"));
    }
    if crate::menu::is_unc_or_device_path(&raw) {
        return Err(format!("UNC and device paths are not allowed for {label}s"));
    }
    if path.components().any(|c| matches!(c, std::path::Component::ParentDir))
        || raw.split(['/', '\\']).any(|seg| seg == "..")
    {
        return Err(format!("Parent directory traversal ('..') is not allowed for {label}s"));
    }
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    Ok(meta)
}

/// Like [`probe_external_subtitle`], formatted for the caller's label mode and UI language.
pub fn probe_external_subtitle_with_ui(path: &Path, mode: TrackLabelMode, ui: UiLang) -> Result<ExternalSubtitleInfo, String> {
    let meta = validate_input_file_path(path, "subtitle file")?;

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let (codec, kind) = match ext.as_str() {
        "srt" => ("subrip", SubtitleKind::Text),
        "ass" => ("ass", SubtitleKind::Text),
        "ssa" => ("ssa", SubtitleKind::Text),
        "vtt" => ("webvtt", SubtitleKind::Text),
        "sub" => {
            use std::io::Read as _;
            let mut f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
            let mut head = [0u8; 4];
            if f.read(&mut head).unwrap_or(0) == 4 && head == [0x00, 0x00, 0x01, 0xBA] {
                return Err(format!(
                    "{}: binary VobSub .sub files are not supported as standalone external subtitles (use .sup or text .sub)",
                    path.display()
                ));
            }
            ("sub", SubtitleKind::Text)
        }
        "sup" => ("hdmv_pgs_subtitle", SubtitleKind::Bitmap),
        "" => return Err(format!("{}: missing subtitle file extension", path.display())),
        other => return Err(format!("{}: unsupported subtitle format '.{other}'", path.display())),
    };

    let (language, title, forced) = guess_subtitle_metadata(path);
    let lang_name = language_name(language.as_deref(), ui);
    let base_label = track_labels(std::iter::once((language.as_deref(), title.as_deref())), &tr(ui, "subtitle"), mode, ui)
        .into_iter()
        .next()
        .unwrap_or_else(|| lang_name.clone());
    let display_label = if forced { format!("{base_label} (forced)") } else { base_label };

    Ok(ExternalSubtitleInfo {
        path: path.to_path_buf(),
        codec: codec.to_string(),
        kind: if kind == SubtitleKind::Text { "text".to_string() } else { "bitmap".to_string() },
        language,
        language_name: lang_name,
        display_label,
        title,
        forced,
        supported: kind == SubtitleKind::Text || crate::subpic::supported(codec),
        placeholder: codec == "hdmv_pgs_subtitle"
            && (is_placeholder_pgs(None, Some(meta.len()))
                || std::fs::read(path).is_ok_and(|sup| is_placeholder_pgs(Some(crate::pgs::display_set_count(&sup)), None))),
    })
}

/// Audio label with the disc's channel layout ("Spanisch - Latino (Stereo)"): keeps a commentary in
/// 5.1 and in stereo apart. Generic labels stay bare.
pub fn with_layout(label: &str, layout: &str, mode: TrackLabelMode) -> String {
    match mode {
        TrackLabelMode::Generic => label.to_string(),
        _ => format!("{label} ({layout})"),
    }
}

/// Matches a user filter (`de`, `ger`, `deu`) against a stream language.
pub fn language_matches(filter: &str, lang: Option<&str>) -> bool {
    let Some(lang) = lang else { return false };
    match (lookup(filter), lookup(lang)) {
        (Some(a), Some(b)) => a.2 == b.2,
        _ => filter.eq_ignore_ascii_case(lang),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
      "streams": [
        {"index": 0, "codec_name": "h264", "codec_type": "video", "width": 1920, "height": 1080,
         "sample_aspect_ratio": "1:1", "display_aspect_ratio": "16:9", "r_frame_rate": "24000/1001",
         "avg_frame_rate": "24000/1001", "field_order": "progressive",
         "disposition": {"default": 1, "forced": 0}},
        {"index": 1, "codec_name": "eac3", "codec_type": "audio", "channels": 6, "channel_layout": "5.1(side)",
         "tags": {"language": "ger", "title": "Deutsch DD+"}, "disposition": {"default": 1, "forced": 0}},
        {"index": 2, "codec_name": "aac", "codec_type": "audio", "channels": 2, "channel_layout": "stereo",
         "tags": {"language": "eng"}},
        {"index": 3, "codec_name": "subrip", "codec_type": "subtitle", "tags": {"language": "ger"},
         "disposition": {"default": 0, "forced": 1}},
        {"index": 4, "codec_name": "hdmv_pgs_subtitle", "codec_type": "subtitle", "width": 1920, "height": 1080,
         "tags": {"language": "und"}},
        {"index": 5, "codec_name": "mjpeg", "codec_type": "video", "width": 600, "height": 900}
      ],
      "chapters": [
        {"id": 1, "start_time": "300.000000", "end_time": "600.000000", "tags": {"title": "Zwei"}},
        {"id": 0, "start_time": "0.000000", "end_time": "300.000000", "tags": {"title": "Eins"}}
      ],
      "format": {"duration": "5400.123000"}
    }"#;

    #[test]
    fn detects_hdr_transfer() {
        let hdr = |t: &str| {
            let json = format!(r#"{{"streams": [{{"index": 0, "codec_name": "hevc", "codec_type": "video", "width": 3840, "height": 2160, "color_transfer": "{t}"}}]}}"#);
            parse_ffprobe_json(Path::new("x.mkv"), &json).unwrap().video.unwrap().hdr
        };
        assert_eq!((hdr("smpte2084"), hdr("arib-std-b67"), hdr("bt709")), (true, true, false));
    }

    #[test]
    fn packet_sizes_give_the_average_bitrate() {
        // 2 × 1,000,000 bytes over 10 s = 1.6 Mbit/s; trailing commas and blank lines are ignored.
        assert_eq!(packet_bps("1000000,
1000000,

", 10.0), Some(1_600_000));
        assert_eq!(packet_bps("", 10.0), None);
    }

    #[test]
    fn parses_ffprobe_json() {
        let i = parse_ffprobe_json(Path::new("x.mkv"), SAMPLE).unwrap();
        assert!((i.duration_secs - 5400.123).abs() < 1e-9);
        let v = i.video.unwrap();
        assert_eq!((v.index, v.width, v.height), (0, 1920, 1080));
        assert!((v.display_aspect - 16.0 / 9.0).abs() < 1e-9);
        assert!((v.fps - 23.976).abs() < 0.001);
        assert!(!v.is_interlaced());

        assert_eq!(i.audio.len(), 2);
        assert_eq!((i.audio[0].index, i.audio[0].channels), (1, 6));
        assert_eq!(i.audio[0].language.as_deref(), Some("ger"));
        assert!(i.audio[0].default);
        assert_eq!(i.audio[1].codec, "aac");

        assert_eq!(i.subtitles.len(), 2);
        assert_eq!(i.subtitles[0].kind, SubtitleKind::Text);
        assert!(i.subtitles[0].forced);
        assert_eq!(i.subtitles[1].kind, SubtitleKind::Bitmap);
        assert_eq!(i.subtitles[1].language, None, "'und' means unknown");
        assert_eq!(i.subtitles[1].width, Some(1920));

        assert_eq!(i.chapters.len(), 2);
        assert_eq!(i.chapters[0].title.as_deref(), Some("Eins"), "sorted by start");
        assert_eq!(i.chapters[1].start_secs, 300.0);
    }

    fn sample() -> MediaInfo {
        parse_ffprobe_json(Path::new("x.mkv"), SAMPLE).unwrap()
    }

    #[test]
    fn first_pts_parsing() {
        assert_eq!(parse_first_pts("11.995000,\n"), Some(11.995));
        assert_eq!(parse_first_pts("-0.005000\n"), Some(-0.005));
        assert_eq!(parse_first_pts("N/A\n\n0.5\n"), Some(0.5));
        assert_eq!(parse_first_pts(""), None);
    }

    #[test]
    fn trim_limits_the_runtime_and_shifts_chapters() {
        let mut i = sample();
        apply_trim(&mut i, Some(100.0), Some(400.0)).unwrap();
        assert_eq!((i.duration_secs, i.trim), (300.0, Some(Trim { start: 100.0, end: 400.0 })));
        // "Eins" (0-300) is clipped to the section, "Zwei" (300-600) starts 200 s in.
        assert_eq!(i.chapters.len(), 2);
        assert_eq!((i.chapters[0].start_secs, i.chapters[0].end_secs), (0.0, 200.0));
        assert_eq!((i.chapters[1].start_secs, i.chapters[1].end_secs), (200.0, 300.0));
        let args: Vec<String> = i.input_args().iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, ["-ss", "100.000", "-to", "400.000", "-i", "x.mkv"]);
        assert_eq!(i.trim_start(), 100.0);

        // Chapters outside the section are dropped.
        let mut i = sample();
        apply_trim(&mut i, Some(350.0), None).unwrap();
        assert_eq!(i.chapters.len(), 1);
        assert!((i.duration_secs - (5400.123 - 350.0)).abs() < 1e-6);

        // The whole file is no trim; nothing given is no trim.
        let mut i = sample();
        apply_trim(&mut i, Some(0.0), Some(5400.123)).unwrap();
        apply_trim(&mut i, None, None).unwrap();
        assert!(i.trim.is_none());
        assert_eq!(i.input_args().len(), 2);
    }

    #[test]
    fn trim_is_validated() {
        let bad = |s, e| {
            let mut i = sample();
            apply_trim(&mut i, s, e).unwrap_err()
        };
        assert!(bad(Some(-1.0), Some(10.0)).contains("Trim"));
        assert!(bad(Some(10.0), Some(10.0)).contains("Trim"));
        assert!(bad(Some(20.0), Some(10.0)).contains("Trim"));
        assert!(bad(Some(0.0), Some(6000.0)).contains("runtime"));
        assert!(bad(Some(10.0), Some(10.5)).contains("at least 1 s"));
        assert!(bad(Some(f64::NAN), None).contains("Trim"));
    }

    #[test]
    fn crop_changes_the_aspect_and_rounds_to_even() {
        // 1920x1080 with 140 px black bars top and bottom (+1 odd pixel at the left).
        let mut i = sample();
        apply_crop(&mut i, Crop { top: 140, bottom: 140, left: 1, right: 0 }).unwrap();
        let v = i.video.unwrap();
        assert_eq!(v.crop, Some(CropRect { x: 0, y: 140, w: 1920, h: 800 }));
        assert!((v.display_aspect - 1920.0 / 800.0).abs() < 1e-9, "{}", v.display_aspect);
        assert_eq!((v.width, v.height), (1920, 1080), "the source frame size stays");

        // Interlaced: vertical edges are multiples of 4.
        let mut i = sample();
        i.video.as_mut().unwrap().field_order = "tt".into();
        apply_crop(&mut i, Crop { top: 6, bottom: 10, left: 0, right: 0 }).unwrap();
        assert_eq!(i.video.unwrap().crop, Some(CropRect { x: 0, y: 4, w: 1920, h: 1080 - 4 - 8 }));

        // Too little left / nothing to do.
        let mut i = sample();
        assert!(apply_crop(&mut i, Crop { top: 500, bottom: 560, left: 0, right: 0 }).unwrap_err().contains("Crop"));
        assert!(apply_crop(&mut i, Crop { top: 0, bottom: 0, left: 1900, right: 0 }).is_err());
        apply_crop(&mut i, Crop::default()).unwrap();
        assert!(i.video.unwrap().crop.is_none());
    }

    #[test]
    fn duration_falls_back_to_stream() {
        let json = r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"mpeg4","width":640,
            "height":480,"sample_aspect_ratio":"0:1","duration":"12.5"}],"format":{}}"#;
        let i = parse_ffprobe_json(Path::new("a.avi"), json).unwrap();
        assert_eq!(i.duration_secs, 12.5);
        assert!((i.video.unwrap().display_aspect - 4.0 / 3.0).abs() < 1e-9);
    }

    /// File with the given `(kind, language, title, name, forced)` streams after a video stream.
    fn tracks(streams: &[(&str, &str, &str, &str, bool)]) -> MediaInfo {
        let json: Vec<String> = streams
            .iter()
            .enumerate()
            .map(|(i, (kind, lang, title, name, forced))| {
                format!(
                    r#"{{"index": {}, "codec_name": "{}", "codec_type": "{kind}", "tags": {{"language": "{lang}", "title": "{title}", "name": "{name}"}}, "disposition": {{"default": 0, "forced": {}}}}}"#,
                    i + 1,
                    if *kind == "audio" { "ac3" } else { "subrip" },
                    u8::from(*forced)
                )
            })
            .collect();
        let json = format!(r#"{{"streams": [{{"index": 0, "codec_name": "h264", "codec_type": "video", "width": 720, "height": 576}}, {}]}}"#, json.join(","));
        parse_ffprobe_json(Path::new("x.mkv"), &json).unwrap()
    }

    fn audio(streams: &[(&str, &str, &str)], mode: TrackLabelMode) -> Vec<String> {
        let s: Vec<_> = streams.iter().map(|&(l, t, n)| ("audio", l, t, n, false)).collect();
        audio_labels(&tracks(&s), mode, UiLang::DE)
    }

    #[test]
    fn smart_labels_follow_the_fallback_chain() {
        let smart = TrackLabelMode::SmartMetadata;
        // P1 tag, P3 single language.
        assert_eq!(audio(&[("spa", "Spanish (Latin America)", ""), ("ger", "", "")], smart), ["Spanisch - Spanish (Latin America)", "Deutsch"]);
        // P2: duplicates without tags are numbered; a tagged duplicate keeps its tag but still counts.
        assert_eq!(audio(&[("spa", "", ""), ("spa", "", "")], smart), ["Spanisch (1)", "Spanisch (2)"]);
        assert_eq!(audio(&[("spa", "Latino", ""), ("spa", "", "")], smart), ["Spanisch - Latino", "Spanisch (2)"]);
        // `ger` and `deu` are the same language; unknown languages are grouped too.
        assert_eq!(audio(&[("ger", "", ""), ("deu", "", ""), ("und", "", ""), ("", "", "")], smart), ["Deutsch (1)", "Deutsch (2)", "Unbekannt (1)", "Unbekannt (2)"]);
        // `name` is used when `title` is missing or junk.
        assert_eq!(audio(&[("eng", "", "Commentary"), ("eng", "SoundHandler", "Director")], smart), ["Englisch - Commentary", "Englisch - Director"]);
    }

    #[test]
    fn junk_and_redundant_tags_are_dropped() {
        let smart = TrackLabelMode::SmartMetadata;
        for junk in ["Spanish", "spanisch", "SPA", "es", "  ", "2", "SoundHandler", &"x".repeat(61)] {
            assert_eq!(audio(&[("spa", junk, "")], smart), ["Spanisch"], "{junk:?}");
        }
        // Two tracks both tagged "Spanish" fall back to numbering instead of identical labels.
        assert_eq!(audio(&[("spa", "Spanish", ""), ("spa", "Spanish", "")], smart), ["Spanisch (1)", "Spanisch (2)"]);
        // Unknown language: only the raw code counts as redundant.
        assert_eq!(audio(&[("xyz", "xyz", ""), ("xyz", "Klingon", "")], smart), ["xyz (1)", "xyz - Klingon"]);
        let info = tracks(&[("audio", "spa", " Latino ", "", false)]);
        assert_eq!(info.audio[0].title.as_deref(), Some("Latino"), "the GUI shows the cleaned tag");
    }

    #[test]
    fn generic_and_language_only_modes() {
        let s = [("spa", "Latino", ""), ("spa", "", "")];
        assert_eq!(audio(&s, TrackLabelMode::Generic), ["Tonspur 1", "Tonspur 2"]);
        assert_eq!(audio(&s, TrackLabelMode::LanguageOnly), ["Spanisch", "Spanisch"]);
        assert_eq!(TrackLabelMode::from_setting("generic"), TrackLabelMode::Generic);
        assert_eq!(TrackLabelMode::from_setting("language"), TrackLabelMode::LanguageOnly);
        assert_eq!(TrackLabelMode::from_setting("smart"), TrackLabelMode::SmartMetadata);
        assert_eq!(TrackLabelMode::from_setting("bogus"), TrackLabelMode::SmartMetadata);
    }

    #[test]
    fn pgs_placeholders_come_from_matroska_statistics_tags() {
        let json = r#"{"streams": [
            {"index": 0, "codec_name": "h264", "codec_type": "video", "width": 1920, "height": 1080},
            {"index": 1, "codec_name": "hdmv_pgs_subtitle", "codec_type": "subtitle",
             "tags": {"language": "eng", "NUMBER_OF_FRAMES-eng": "2", "NUMBER_OF_BYTES-eng": "2650"}},
            {"index": 2, "codec_name": "hdmv_pgs_subtitle", "codec_type": "subtitle",
             "tags": {"language": "ger", "NUMBER_OF_FRAMES": "1840", "NUMBER_OF_BYTES": "31457280"}},
            {"index": 3, "codec_name": "hdmv_pgs_subtitle", "codec_type": "subtitle", "tags": {"language": "fre"}},
            {"index": 4, "codec_name": "subrip", "codec_type": "subtitle", "tags": {"NUMBER_OF_FRAMES": "1"}}
        ]}"#;
        let i = parse_ffprobe_json(Path::new("x.mkv"), json).unwrap();
        let flags: Vec<bool> = i.subtitles.iter().map(|s| s.placeholder).collect();
        assert_eq!(flags, [true, false, false, false]);
    }

    #[test]
    fn subtitle_labels_mark_forced_tracks() {
        let info = tracks(&[("subtitle", "ger", "", "", true), ("subtitle", "ger", "SDH", "", false), ("audio", "ger", "", "", false)]);
        assert_eq!(subtitle_labels(&info, TrackLabelMode::SmartMetadata, UiLang::DE), ["Deutsch (1) (forced)", "Deutsch - SDH"]);
        assert_eq!(subtitle_labels(&info, TrackLabelMode::Generic, UiLang::DE), ["Untertitel 1 (forced)", "Untertitel 2"]);
        assert_eq!(audio_labels(&info, TrackLabelMode::SmartMetadata, UiLang::DE), ["Deutsch"], "audio and subtitles are numbered apart");
    }

    #[test]
    fn labels_follow_the_ui_language() {
        let en = UiLang::EN;
        let info = tracks(&[("audio", "eng", "", "Commentary", false), ("subtitle", "ger", "", "", true), ("subtitle", "xx1", "", "", false)]);
        assert_eq!(audio_labels(&info, TrackLabelMode::SmartMetadata, en), ["English - Commentary"]);
        assert_eq!(audio_labels(&info, TrackLabelMode::Generic, en), ["Audio 1"]);
        assert_eq!(subtitle_labels(&info, TrackLabelMode::Generic, en), ["Subtitle 1 (forced)", "Subtitle 2"]);
        assert_eq!(language_name(None, en), "Unknown");
        assert_eq!(language_name(Some("ger"), en), "German");
    }

    #[test]
    fn own_audio_names_replace_the_generated_label() {
        let mut info = tracks(&[("audio", "spa", "Latino", "", false), ("audio", "ger", "", "", false)]);
        info.audio_names.insert(info.audio[0].index, "Kommentar".into());
        assert_eq!(audio_labels(&info, TrackLabelMode::SmartMetadata, UiLang::DE), ["Kommentar", "Deutsch"]);
    }

    #[test]
    fn channel_suffix_keeps_equal_tags_apart() {
        let smart = TrackLabelMode::SmartMetadata;
        assert_eq!(with_layout("Englisch - Commentary", "5.1", smart), "Englisch - Commentary (5.1)");
        assert_eq!(with_layout("Englisch - Commentary", "Stereo", smart), "Englisch - Commentary (Stereo)");
        assert_eq!(with_layout("Spanisch", "Stereo", TrackLabelMode::LanguageOnly), "Spanisch (Stereo)");
        assert_eq!(with_layout("Tonspur 1", "Stereo", TrackLabelMode::Generic), "Tonspur 1");
    }

    #[test]
    fn languages() {
        assert_eq!(iso639_1("ger"), Some("de"));
        assert_eq!(iso639_1("deu"), Some("de"));
        assert_eq!(iso639_1("ENG"), Some("en"));
        assert_eq!(iso639_1("xyz"), None);
        assert_eq!(language_name(Some("fre"), UiLang::DE), "Französisch");
        assert_eq!(language_name(None, UiLang::DE), "Unbekannt");
        assert!(language_matches("de", Some("ger")));
        assert!(!language_matches("en", Some("ger")));
        assert!(!language_matches("de", None));
    }

    #[test]
    fn parses_scene_timestamps_from_showinfo_log() {
        let log = "\
Input #0, matroska,webm, from 'movie.mkv':
[Parsed_showinfo_1 @ 000001b67b086d80] config in time_base: 1/1000, frame_rate: 25/1
[Parsed_showinfo_1 @ 000001b67b086d80] n:   0 pts:  40960 pts_time:4       duration:   1024 duration_time:0.1     fmt:yuv420p
[Parsed_other_0 @ 0x1234] n: 1 pts_time:99.5 should be ignored
[Parsed_showinfo_1 @ 000001b67b086d80] n:   1 pts:  12345 pts_time:12.345  duration:   1024
[Parsed_showinfo_1 @ 000001b67b086d80] n:   2 pts:  NOPTS pts_time:NOPTS   duration:   1024
[Parsed_showinfo_1 @ 000001b67b086d80] n:   3 pts:     -5 pts_time:-0.5    duration:   1024
[Parsed_showinfo_1 @ 000001b67b086d80] n:   4 pts:      0 pts_time:nan     duration:   1024
[Parsed_showinfo_1 @ 000001b67b086d80] n:   5 pts:      0 pts_time:inf     duration:   1024
[Parsed_showinfo_1 @ 000001b67b086d80] n:   6 pts:      0 pts_time:0       duration:   1024
[Parsed_showinfo_1 @ 000001b67b086d80] color_range:unknown color_space:unknown
";
        assert_eq!(parse_scene_timestamps(log, 0.0), vec![4.0, 12.345, 0.0]);
        assert_eq!(parse_scene_timestamps(log, 10.5), vec![14.5, 22.845, 10.5]);
    }

    #[test]
    fn filters_scene_chapters_with_gap_margin_rounding_and_cap() {
        // Unsorted, non-finite, too-close, and out-of-range timestamps.
        let raw = [
            f64::NAN,
            f64::INFINITY,
            5.0,
            24.99,  // < 10.0 + 15.0
            60.16,  // kept later -> 60.2
            25.04,  // >= 25.0 -> kept (25.0), last becomes 25.04
            40.02,  // 40.02 - 25.04 = 14.98 < 15.0 -> skipped
            40.05,  // 40.05 - 25.04 = 15.01 >= 15.0 -> kept (40.1), last becomes 40.05
            99.01,  // > 100.0 - 1.0 -> skipped
            99.0,   // == 100.0 - 1.0 -> kept (99.0)
        ];
        assert_eq!(
            filter_scene_chapters(&raw, 10.0, 100.0, MIN_SCENE_GAP_SECS),
            vec![25.0, 40.1, 60.2, 99.0]
        );

        // Short range where no chapter fits returns empty.
        assert!(filter_scene_chapters(&[15.0, 16.0], 0.0, 15.5, MIN_SCENE_GAP_SECS).is_empty());

        // Capped at MAX_CHAPTERS - 1 (98 cuts, leaving slot 1 for the start chapter).
        let many: Vec<f64> = (1..=120).map(|i| i as f64 * 20.0).collect();
        let capped = filter_scene_chapters(&many, 0.0, 3000.0, MIN_SCENE_GAP_SECS);
        assert_eq!(capped.len(), crate::author::MAX_CHAPTERS - 1);
        assert_eq!(capped.first().copied(), Some(20.0));
        assert_eq!(capped.last().copied(), Some(98.0 * 20.0));
    }

    #[test]
    fn detect_scene_chapters_on_synthetic_clip_untrimmed_and_trimmed() {
        // Short clip skips ffmpeg completely without spawning.
        let skipped = detect_scene_chapters(
            Path::new("nonexistent-ffmpeg-binary"),
            Path::new("nonexistent.mp4"),
            None,
            None,
            10.0,
            DEFAULT_SCENE_THRESHOLD,
            MIN_SCENE_GAP_SECS,
        )
        .unwrap();
        assert!(skipped.is_empty());

        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        // Only this platform's binary: a shared checkout (WSL) would otherwise run bin/ffmpeg.exe with Linux paths.
        let Some(ffmpeg) = Some(root.join(format!("bin/ffmpeg{}", std::env::consts::EXE_SUFFIX))).filter(|p| p.is_file()) else {
            return;
        };

        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = TempDir(std::env::temp_dir().join(format!("cx_scene_detect_{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        std::fs::create_dir_all(&dir.0).unwrap();
        let clip = dir.0.join("scenes.mp4");

        // 10 s clip at 10 fps with black->white->black->white cuts at 2.0 s, 5.0 s, and 7.5 s.
        let gen = crate::tools::blocking_tool_command(&ffmpeg)
            .args([
                "-y",
                "-hide_banner",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=160x120:r=10:d=10,format=yuv420p",
                "-vf",
                "drawbox=enable='between(t,2.0,4.99)+gte(t,7.5)':color=white:t=fill",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "10",
            ])
            .arg(&clip)
            .output()
            .unwrap();
        assert!(gen.status.success(), "synthetic clip failed: {}", String::from_utf8_lossy(&gen.stderr));

        let untrimmed = detect_scene_chapters(&ffmpeg, &clip, None, None, 10.0, DEFAULT_SCENE_THRESHOLD, 2.0).unwrap();
        assert_eq!(untrimmed, vec![2.0, 5.0, 7.5]);

        let trimmed = detect_scene_chapters(&ffmpeg, &clip, Some(3.0), Some(9.0), 10.0, DEFAULT_SCENE_THRESHOLD, 1.5).unwrap();
        assert_eq!(trimmed, vec![5.0, 7.5]);
    }

    #[test]
    fn probes_external_subtitles_and_guesses_languages() {
        let dir = std::env::temp_dir().join(format!("cx_ext_sub_probe_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let cases = [
            ("movie.en.srt", "subrip", "text", Some("eng"), "English", "English", None, false),
            ("movie.deu.ass", "ass", "text", Some("deu"), "German", "German", None, false),
            ("movie.ger.forced.srt", "subrip", "text", Some("ger"), "German", "German (forced)", None, true),
            ("movie.rus.vtt", "webvtt", "text", Some("rus"), "Russian", "Russian", None, false),
            ("movie.en.sdh.ssa", "ssa", "text", Some("eng"), "English", "English - SDH", Some("SDH"), false),
            ("movie.sub", "sub", "text", None, "Unknown", "Unknown", None, false),
            ("movie.fre.sup", "hdmv_pgs_subtitle", "bitmap", Some("fre"), "French", "French", None, false),
        ];

        for (name, codec, kind, lang, lang_name, label, title, forced) in cases {
            let p = dir.join(name);
            std::fs::write(&p, b"1\n00:00:01,000 --> 00:00:02,000\nHi\n").unwrap();
            let info = probe_external_subtitle(&p).unwrap();
            assert_eq!(info.codec, codec, "{name}");
            assert_eq!(info.kind, kind, "{name}");
            assert_eq!(info.language.as_deref(), lang, "{name}");
            assert_eq!(info.language_name, lang_name, "{name}");
            assert_eq!(info.display_label, label, "{name}");
            assert_eq!(info.title.as_deref(), title, "{name}");
            assert_eq!(info.forced, forced, "{name}");
            assert!(info.supported, "{name}");
        }

        // Rejects unsupported extension, directory, missing file, UNC/device paths, binary VobSub .sub.
        let txt = dir.join("notes.txt");
        std::fs::write(&txt, b"hello").unwrap();
        assert!(probe_external_subtitle(&txt).is_err());
        assert!(probe_external_subtitle(&dir).is_err());
        assert!(probe_external_subtitle(&dir.join("missing.srt")).is_err());
        assert!(probe_external_subtitle(Path::new(r"\\server\share\sub.srt")).is_err());
        assert!(probe_external_subtitle(Path::new(r"\\?\C:\sub.srt")).is_err());
        assert!(probe_external_subtitle(Path::new("../sub.srt")).is_err());
        assert!(probe_external_subtitle(&dir.join("..").join("sub.srt")).is_err());

        let vobsub = dir.join("binary.sub");
        std::fs::write(&vobsub, b"\x00\x00\x01\xba\x44\x00\x04").unwrap();
        assert!(probe_external_subtitle(&vobsub).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_subtitle_labels_numbers_embedded_and_external_together() {
        let info = tracks(&[("subtitle", "eng", "", "", false)]);
        let ext = vec![ExternalSubtitle { path: PathBuf::from("a.en.srt"), language: Some("eng".into()), title: None, forced: true }];
        assert_eq!(
            all_subtitle_labels(&info, &ext, TrackLabelMode::SmartMetadata, UiLang::EN),
            vec!["English (1)", "English (2) (forced)"]
        );
    }
}
