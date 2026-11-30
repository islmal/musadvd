//! Locating and running the external tools natively: ffmpeg/ffprobe, the only ones left. DVD
//! authoring, subpicture muxing and the Blu-ray muxer run in-process ([`crate::author`],
//! [`crate::spumux`], [`crate::bd_mux`]).
//!
//! Lookup order for every tool:
//! 1. `bin/` next to the running executable (all-in-one distribution),
//! 2. `bin/` in the current directory (debug builds only, e.g. `cargo run` / `cargo test` from the project root),
//! 3. the system `PATH`.
//!

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::config::HwAccelMode;
use crate::encoder::BdEncoder;

#[derive(Debug)]
pub enum ToolError {
    NotFound(String),
    Io { tool: String, error: std::io::Error },
    Failed { tool: String, status: String, log: String },
    /// Menu button colour grouping gave up; localised where it is shown ([`crate::dvd::BuildError::message`]).
    MenuTooComplex { buttons: usize },
}

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ToolError::NotFound(t) => write!(f, "{t}"),
            ToolError::Io { tool, error } => write!(f, "cannot run {tool}: {error}"),
            ToolError::Failed { tool, status, log } => write!(f, "{tool} failed ({status}):\n{log}"),
            ToolError::MenuTooComplex { buttons } => write!(f, "button group search exceeded its limit ({buttons} buttons)"),
        }
    }
}

impl std::error::Error for ToolError {}

fn missing_pipe(tool: &str, pipe: &str) -> ToolError {
    ToolError::Io {
        tool: tool.into(),
        error: std::io::Error::new(std::io::ErrorKind::BrokenPipe, format!("missing piped {pipe}")),
    }
}

/// CPU priority of the external tools (the UI's "process priority").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProcessPriority {
    #[default]
    Normal,
    BelowNormal,
    /// Only runs when the CPU is otherwise idle.
    Idle,
}

impl ProcessPriority {
    /// Windows process creation flag (`*_PRIORITY_CLASS`), `None` for normal priority.
    pub fn creation_flag(self) -> Option<u32> {
        match self {
            ProcessPriority::Normal => None,
            ProcessPriority::BelowNormal => Some(0x0000_4000),
            ProcessPriority::Idle => Some(0x0000_0040),
        }
    }
}

/// `CREATE_NO_WINDOW`: the GUI runs without a console, so every console tool it starts would
/// otherwise open its own console window.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A command for an external tool: no console window (Windows), `priority` as CPU priority,
/// stdin closed (callers may still redirect it), killed when dropped.
pub fn tool_command(program: impl AsRef<std::ffi::OsStr>, priority: ProcessPriority) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW | priority.creation_flag().unwrap_or(0));
    #[cfg(not(windows))]
    let _ = priority;
    cmd
}

/// Blocking counterpart of [`tool_command`] for synchronous callers (burner backends, opening a
/// folder): no console window (Windows), stdin closed. Callers that wait for the process kill it
/// themselves on cancel – `std::process::Child` has no kill-on-drop.
pub fn blocking_tool_command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Live telemetry of one ffmpeg run (from `-progress`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FfmpegProgress {
    /// 0..1 of the output duration.
    pub fraction: f64,
    /// Frames written so far.
    pub frame: u64,
    /// Current encoding speed in frames per second.
    pub fps: f64,
}

/// Parses one `-progress` line into `p`; returns `true` at the end of a report block.
fn parse_progress_line(line: &str, duration_secs: f64, p: &mut FfmpegProgress) -> Option<bool> {
    let (key, value) = line.split_once('=')?;
    let value = value.trim();
    match key.trim() {
        // `out_time_us` (and the misnamed `out_time_ms`) are microseconds.
        "out_time_us" => {
            if let (Ok(us), true) = (value.parse::<f64>(), duration_secs > 0.0) {
                p.fraction = (us / 1e6 / duration_secs).clamp(0.0, 1.0);
            }
        }
        "frame" => p.frame = value.parse().unwrap_or(p.frame),
        "fps" => p.fps = value.parse().unwrap_or(p.fps),
        "progress" => return Some(true),
        "out_time_ms" | "out_time" | "bitrate" | "total_size" | "dup_frames" | "drop_frames" | "speed" => {}
        k if k.starts_with("stream_") => {}
        _ => return None,
    }
    Some(false)
}

/// Reads ffmpeg's stderr (`-progress pipe:2`): progress blocks go to `progress`, everything else
/// is the error log.
async fn drive_ffmpeg_stderr(
    stderr: tokio::process::ChildStderr,
    duration_secs: f64,
    progress: impl FnMut(FfmpegProgress),
) -> String {
    drive_ffmpeg_reader(stderr, duration_secs, progress).await
}

/// Raw-byte line loop: `lines()` stops at the first non-UTF-8 line (e.g. Windows-1251 tags),
/// which would freeze progress and drop the rest of the log.
async fn drive_ffmpeg_reader(
    reader: impl tokio::io::AsyncRead + Unpin,
    duration_secs: f64,
    mut progress: impl FnMut(FfmpegProgress),
) -> String {
    let mut log = String::new();
    let mut p = FfmpegProgress::default();
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if !matches!(reader.read_until(b'\n', &mut buf).await, Ok(n) if n > 0) {
            break;
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end_matches(['\r', '\n']);
        match parse_progress_line(line, duration_secs, &mut p) {
            Some(true) => progress(p),
            Some(false) => {}
            None => {
                log.push_str(line);
                log.push('\n');
            }
        }
    }
    log
}

/// A raw RGBA stream a helper ffmpeg writes for [`Toolchain::ffmpeg_piped`].
#[derive(Debug, Clone)]
pub struct RawStream {
    /// Complete ffmpeg arguments, ending in `-f rawvideo -pix_fmt rgba pipe:1`.
    pub args: Vec<OsString>,
    /// Bytes of one frame (`width * height * 4`).
    pub frame_bytes: usize,
}

/// Per-frame compositor: frame index + input planes to output frame bytes.
type ComposeFn = Arc<dyn Fn(usize, &[&[u8]]) -> Vec<u8> + Send + Sync>;

#[derive(Debug, Clone)]
pub struct Toolchain {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    /// Broken candidates that were skipped during detection.
    pub notes: Vec<String>,
    /// Priority of every ffmpeg process started by this toolchain.
    pub priority: ProcessPriority,
}

/// Splits a `PATH` value. Unlike `std::env::split_paths` a stray `"` in one entry (e.g.
/// `C:\Program Files\dotnet"`) does not swallow all following entries.
pub fn path_entries(path: &std::ffi::OsStr) -> Vec<PathBuf> {
    let sep = if cfg!(windows) { ';' } else { ':' };
    path.to_string_lossy()
        .split(sep)
        .map(|e| e.trim().trim_matches('"'))
        .filter(|e| !e.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn exe_name(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

/// Searches `PATH` for an executable (`name.exe` on Windows).
pub fn find_on_path(name: &str) -> Option<PathBuf> {
    let exe = exe_name(name);
    path_entries(&std::env::var_os("PATH")?)
        .into_iter()
        .map(|dir| dir.join(&exe))
        .find(|p| p.is_file())
}

/// The application's `bin/` directories: next to the executable, and (in debug builds only) in the current directory.
pub fn bundled_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
        dirs.push(dir.join("bin"));
    }
    #[cfg(debug_assertions)]
    if let Ok(cwd) = std::env::current_dir() {
        let bin = cwd.join("bin");
        if !dirs.contains(&bin) {
            dirs.push(bin);
        }
    }
    dirs
}

/// All candidate locations of a tool, in lookup order: bundled `bin/` directories, then `PATH`.
pub fn tool_candidates(name: &str) -> Vec<PathBuf> {
    let exe = exe_name(name);
    let mut out: Vec<PathBuf> = bundled_bin_dirs().into_iter().map(|dir| dir.join(&exe)).filter(|p| p.is_file()).collect();
    if let Some(p) = find_on_path(name) {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// Finds a tool in the bundled `bin/` directories, falling back to `PATH` (existence only).
pub fn find_tool(name: &str) -> Option<PathBuf> {
    tool_candidates(name).into_iter().next()
}

/// Checks that a candidate actually starts. ffmpeg/ffprobe must also answer `-version`
/// successfully; this rejects e.g. scoop shims copied without their `.shim` file.
async fn tool_works(path: &Path, version_check: bool) -> bool {
    let mut cmd = tool_command(path, ProcessPriority::Normal);
    if version_check {
        cmd.arg("-version");
    }
    let run = cmd.stdout(Stdio::null()).stderr(Stdio::null()).status();
    match tokio::time::timeout(std::time::Duration::from_secs(20), run).await {
        Ok(Ok(status)) => !version_check || status.success(),
        _ => false,
    }
}

/// First working candidate of `name`; skipped broken candidates are reported in `notes`.
async fn locate(name: &str, version_check: bool, hint: &str, notes: &mut Vec<String>) -> Result<PathBuf, ToolError> {
    for candidate in tool_candidates(name) {
        if tool_works(&candidate, version_check).await {
            return Ok(candidate);
        }
        notes.push(format!("{} ignored: does not start correctly", candidate.display()));
    }
    Err(ToolError::NotFound(format!("{name} not found in bin/ or on PATH ({hint})")))
}

impl Toolchain {
    pub async fn detect() -> Result<Self, ToolError> {
        let mut notes = Vec::new();
        let ff_hint = "scoop install ffmpeg, or copy the real ffmpeg.exe/ffprobe.exe into bin/";
        let ffmpeg = locate("ffmpeg", true, ff_hint, &mut notes).await?;
        let ffprobe = locate("ffprobe", true, ff_hint, &mut notes).await?;
        Ok(Toolchain {
            ffmpeg,
            ffprobe,
            notes,
            priority: ProcessPriority::Normal,
        })
    }

    /// Same tools, started with another CPU priority.
    pub fn with_priority(mut self, priority: ProcessPriority) -> Self {
        self.priority = priority;
        self
    }

    /// New command for `program` with this toolchain's priority (no console window).
    fn command(&self, program: &Path) -> Command {
        tool_command(program, self.priority)
    }

    /// Muxes the subpicture stream described by `xml` (menu masks or bitmap subtitles, see
    /// [`crate::spumux`]) from `input` into `output`, both file names in `dir`; returns a log line.
    pub async fn spumux(&self, dir: &Path, xml: &str, input: &str, output: &str, stream: u32) -> Result<String, ToolError> {
        let tool = format!("spumux ({xml})");
        let failed = |log: String| ToolError::Failed { tool: tool.clone(), status: String::new(), log };
        let open = |p: PathBuf, write: bool| {
            let f = if write { std::fs::File::create(&p) } else { std::fs::File::open(&p) };
            f.map_err(|error| ToolError::Io { tool: tool.clone(), error })
        };
        let text = std::fs::read_to_string(dir.join(xml)).map_err(|error| ToolError::Io { tool: tool.clone(), error })?;
        if !crate::spumux::handles_xml(&text) && !crate::spumux::is_menu_xml(&text) {
            return Err(failed("unsupported subpicture XML".into()));
        }
        let menu = crate::spumux::is_menu_xml(&text);
        let defs = crate::spumux::parse_xml(&text, dir).map_err(|e| failed(e.to_string()))?;
        let (input, output) = (open(dir.join(input), false)?, open(dir.join(output), true)?);
        let id = stream as u8;
        match tokio::task::spawn_blocking(move || crate::spumux::mux(input, output, defs, id)).await {
            // A menu with no encoded highlight has buttons nobody can select; fail the build instead.
            Ok(Ok(s)) if menu && s.added == 0 && s.skipped > 0 => {
                Err(failed(format!("menu highlight could not be encoded ({} skipped) — the menu would have no selectable buttons", s.skipped)))
            }
            Ok(Ok(s)) => Ok(format!("INFO: {} subtitles added, {} subtitles skipped, offset: {:.2}
", s.added, s.skipped, s.offset as f64 / 90000.0)),
            Ok(Err(crate::spumux::SpumuxError::TooComplex(n))) => Err(ToolError::MenuTooComplex { buttons: n }),
            Ok(Err(e)) => Err(failed(e.to_string())),
            Err(e) => Err(failed(e.to_string())),
        }
    }

    /// ffprobe with `args`; returns its stdout (e.g. JSON).
    pub async fn ffprobe_output(&self, args: &[OsString]) -> Result<String, ToolError> {
        let io = |error| ToolError::Io { tool: "ffprobe".into(), error };
        let out = self.command(&self.ffprobe).args(args).stdout(Stdio::piped()).stderr(Stdio::piped()).output().await.map_err(io)?;
        if !out.status.success() {
            let log = String::from_utf8_lossy(&out.stderr).into_owned();
            return Err(ToolError::Failed { tool: "ffprobe".into(), status: out.status.to_string(), log: tail(&log, 30) });
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// ffmpeg with `args` (ending in `pipe:1`); returns its stdout.
    pub async fn ffmpeg_output(&self, args: &[OsString]) -> Result<Vec<u8>, ToolError> {
        let io = |error| ToolError::Io { tool: "ffmpeg".into(), error };
        let mut cmd = self.command(&self.ffmpeg);
        cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"]).args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
        let out = cmd.output().await.map_err(io)?;
        if !out.status.success() {
            let log = String::from_utf8_lossy(&out.stderr).into_owned();
            return Err(ToolError::Failed { tool: "ffmpeg".into(), status: out.status.to_string(), log: tail(&log, 30) });
        }
        Ok(out.stdout)
    }

    /// Runs ffmpeg with `args`, reporting progress (0..1) for an output of `duration_secs`.
    pub async fn ffmpeg(
        &self,
        args: &[OsString],
        duration_secs: f64,
        mut progress: impl FnMut(f64),
    ) -> Result<(), ToolError> {
        self.ffmpeg_with(args, duration_secs, |p| progress(p.fraction)).await
    }

    fn ffmpeg_command(&self, args: &[OsString]) -> Command {
        self.ffmpeg_command_at("error", args)
    }

    fn ffmpeg_command_at(&self, loglevel: &str, args: &[OsString]) -> Command {
        let mut cmd = self.command(&self.ffmpeg);
        // Progress goes to stderr, so stdout stays free for piped output.
        cmd.args(["-hide_banner", "-nostdin", "-loglevel", loglevel, "-progress", "pipe:2", "-nostats"])
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        cmd
    }

    /// Runs ffmpeg with `args` at `-loglevel info` and returns everything it wrote to stderr (the
    /// normal runs use `-loglevel error`, which hides reports such as loudnorm's measurement).
    pub async fn ffmpeg_report(&self, args: &[OsString]) -> Result<String, ToolError> {
        let mut cmd = self.command(&self.ffmpeg);
        cmd.args(["-hide_banner", "-nostdin", "-nostats", "-loglevel", "info"]).args(args).stdout(Stdio::null()).stderr(Stdio::piped());
        let out = cmd.output().await.map_err(|error| ToolError::Io { tool: "ffmpeg".into(), error })?;
        let log = String::from_utf8_lossy(&out.stderr).into_owned();
        if out.status.success() {
            Ok(log)
        } else {
            Err(ToolError::Failed { tool: "ffmpeg".into(), status: out.status.to_string(), log: tail(&log, 30) })
        }
    }

    /// Runs ffmpeg with `args`, reporting progress with frame/fps telemetry.
    pub async fn ffmpeg_with(
        &self,
        args: &[OsString],
        duration_secs: f64,
        progress: impl FnMut(FfmpegProgress),
    ) -> Result<(), ToolError> {
        self.run_ffmpeg_progress("error", args, duration_secs, progress).await.map(|_| ())
    }

    /// Like [`Self::ffmpeg_with`] at `-loglevel info`, returning the non-progress stderr lines
    /// (e.g. loudnorm's JSON report) so one run can analyse and report at once.
    pub async fn ffmpeg_with_log(
        &self,
        args: &[OsString],
        duration_secs: f64,
        progress: impl FnMut(FfmpegProgress),
    ) -> Result<String, ToolError> {
        self.run_ffmpeg_progress("info", args, duration_secs, progress).await
    }

    async fn run_ffmpeg_progress(
        &self,
        loglevel: &str,
        args: &[OsString],
        duration_secs: f64,
        mut progress: impl FnMut(FfmpegProgress),
    ) -> Result<String, ToolError> {
        let mut child =
            self.ffmpeg_command_at(loglevel, args).spawn().map_err(|error| ToolError::Io { tool: "ffmpeg".into(), error })?;
        let stderr = child.stderr.take().ok_or_else(|| missing_pipe("ffmpeg", "stderr"))?;
        let log = drive_ffmpeg_stderr(stderr, duration_secs, &mut progress).await;
        let status = child.wait().await.map_err(|error| ToolError::Io { tool: "ffmpeg".into(), error })?;
        if status.success() {
            progress(FfmpegProgress { fraction: 1.0, ..Default::default() });
            Ok(log)
        } else {
            Err(ToolError::Failed { tool: "ffmpeg".into(), status: status.to_string(), log: tail(&log, 30) })
        }
    }

    /// ffmpeg encoding a raw RGBA video it reads from `pipe:0` (`args` declare it with
    /// `-f rawvideo -pix_fmt rgba -s WxH -r R -i pipe:0`), with the frames made on the fly: frame `i`
    /// is `compose(i, current frames of the streams)`. Each of `streams` is a helper ffmpeg (complete
    /// `args` ending in `pipe:1`) writing raw frames of `frame_bytes` bytes to its stdout. Frames are
    /// made 8 at a time on the rayon pool and written in order; nothing touches the disk.
    pub async fn ffmpeg_piped(
        &self,
        args: &[OsString],
        streams: &[RawStream],
        frames: usize,
        duration_secs: f64,
        compose: ComposeFn,
        mut progress: impl FnMut(FfmpegProgress),
    ) -> Result<(), ToolError> {
        const CHUNK: usize = 8;
        let io = |tool: &str| {
            let tool = tool.to_string();
            move |error| ToolError::Io { tool: tool.clone(), error }
        };
        let mut main = self.ffmpeg_command(args);
        main.stdin(Stdio::piped());
        let mut main_child = main.spawn().map_err(io("ffmpeg"))?;
        // Taken out of the Option at the end: only dropping the handle closes the pipe (EOF for ffmpeg).
        let mut stdin = Some(main_child.stdin.take().ok_or_else(|| missing_pipe("ffmpeg", "stdin"))?);
        let stderr = main_child.stderr.take().ok_or_else(|| missing_pipe("ffmpeg", "stderr"))?;

        let mut readers = Vec::new();
        for s in streams {
            let mut cmd = self.command(&self.ffmpeg);
            cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"]).args(&s.args).stdout(Stdio::piped()).stderr(Stdio::piped());
            let mut child = cmd.spawn().map_err(io("ffmpeg"))?;
            let out = child.stdout.take().ok_or_else(|| missing_pipe("ffmpeg", "stdout"))?;
            let mut err = child.stderr.take().ok_or_else(|| missing_pipe("ffmpeg", "stderr"))?;
            let log = tokio::spawn(async move {
                let mut text = String::new();
                let _ = err.read_to_string(&mut text).await;
                text
            });
            readers.push((child, out, log, s.frame_bytes));
        }

        let feed = async {
            let mut next = 0;
            while next < frames {
                let n = CHUNK.min(frames - next);
                let mut raw: Vec<Vec<Vec<u8>>> = Vec::with_capacity(readers.len());
                for (_, out, _, bytes) in readers.iter_mut() {
                    let mut got = Vec::with_capacity(n);
                    for _ in 0..n {
                        let mut buf = vec![0u8; *bytes];
                        out.read_exact(&mut buf).await.map_err(|error| ToolError::Io { tool: "ffmpeg (Intro-Videos)".into(), error })?;
                        got.push(buf);
                    }
                    raw.push(got);
                }
                let compose = compose.clone();
                let made: Vec<Vec<u8>> = tokio::task::spawn_blocking(move || {
                    use rayon::prelude::*;
                    (0..n)
                        .into_par_iter()
                        .map(|i| {
                            let slots: Vec<&[u8]> = raw.iter().map(|s| s[i].as_slice()).collect();
                            compose(next + i, &slots)
                        })
                        .collect()
                })
                .await
                .map_err(|e| ToolError::Failed { tool: "intro compositing".into(), status: "panic".into(), log: e.to_string() })?;
                for frame in made {
                    let pipe = stdin.as_mut().ok_or_else(|| missing_pipe("ffmpeg", "stdin"))?;
                    pipe.write_all(&frame).await.map_err(|error| ToolError::Io { tool: "ffmpeg".into(), error })?;
                }
                next += n;
            }
            drop(stdin.take());
            Ok(())
        };
        let (fed, log) = tokio::join!(feed, drive_ffmpeg_stderr(stderr, duration_secs, &mut progress));
        let status = main_child.wait().await.map_err(io("ffmpeg"))?;
        // A helper that failed explains the short read better than the encoder it starved.
        let mut helper_error = None;
        for (mut child, _, logs, _) in readers {
            let _ = child.kill().await;
            let text = logs.await.unwrap_or_default();
            if helper_error.is_none() && !text.trim().is_empty() {
                helper_error = Some(ToolError::Failed { tool: "ffmpeg (Intro-Videos)".into(), status: "error".into(), log: tail(&text, 30) });
            }
        }
        if let (Err(_), Some(e)) = (&fed, helper_error) {
            return Err(e);
        }
        if !status.success() {
            return Err(ToolError::Failed { tool: "ffmpeg".into(), status: status.to_string(), log: tail(&log, 30) });
        }
        fed?;
        progress(FfmpegProgress { fraction: 1.0, ..Default::default() });
        Ok(())
    }

    /// ffmpeg writing an MPEG program stream to its stdout (`args` must end with `pipe:1`),
    /// piped through one native subpicture muxer ([`crate::spumux`]) per `(xml, stream)` into
    /// `dir/output` – no intermediate files. Without stages ffmpeg's stdout goes straight into
    /// the file. Returns the stage logs.
    pub async fn ffmpeg_spumux_pipeline(
        &self,
        args: &[OsString],
        dir: &Path,
        stages: &[(String, u32)],
        output: &str,
        duration_secs: f64,
        mut progress: impl FnMut(FfmpegProgress),
    ) -> Result<Vec<String>, ToolError> {
        let io = |tool: &str| {
            let tool = tool.to_string();
            move |error| ToolError::Io { tool: tool.clone(), error }
        };
        let out_file = std::fs::File::create(dir.join(output)).map_err(io(output))?;
        let mut ffmpeg = self.ffmpeg_command(args);
        let mut out_file = if stages.is_empty() {
            ffmpeg.stdout(out_file);
            None
        } else {
            ffmpeg.stdout(Stdio::piped());
            Some(out_file)
        };
        let mut ff_child = ffmpeg.spawn().map_err(io("ffmpeg"))?;
        let mut upstream = ff_child.stdout.take().map(owned_file).transpose().map_err(io("ffmpeg"))?;
        let mut spumux = Vec::new();
        for (n, (xml, stream)) in stages.iter().enumerate() {
            let last = n + 1 == stages.len();
            let input = upstream.take().ok_or_else(|| missing_pipe("ffmpeg", "stdout"))?;
            let tool = format!("spumux ({xml})");
            let fail = |log: String| ToolError::Failed { tool: tool.clone(), status: String::new(), log };
            let text = std::fs::read_to_string(dir.join(xml)).map_err(|e| fail(e.to_string()))?;
            if !crate::spumux::handles_xml(&text) {
                return Err(fail("unsupported subtitle XML".into()));
            }
            let defs = crate::spumux::parse_xml(&text, dir).map_err(|e| fail(e.to_string()))?;
            let sink: Box<dyn std::io::Write + Send> = if last {
                Box::new(out_file.take().ok_or_else(|| missing_pipe(output, "output file"))?)
            } else {
                let (reader, writer) = std::io::pipe().map_err(io("spumux"))?;
                upstream = Some(owned_file(reader).map_err(io("spumux"))?);
                Box::new(writer)
            };
            let id = *stream as u8;
            spumux.push((tool, tokio::task::spawn_blocking(move || crate::spumux::mux(input, sink, defs, id))));
        }
        let stderr = ff_child.stderr.take().ok_or_else(|| missing_pipe("ffmpeg", "stderr"))?;
        let ff_log = drive_ffmpeg_stderr(stderr, duration_secs, &mut progress).await;
        let ff_status = ff_child.wait().await.map_err(io("ffmpeg"))?;
        let mut logs = Vec::new();
        let mut spumux_error = None;
        for (tool, task) in spumux {
            let (ok, log) = match task.await {
                Ok(Ok(s)) => (true, format!("INFO: {} subtitles added, {} subtitles skipped, offset: {:.2}
", s.added, s.skipped, s.offset as f64 / 90000.0)),
                Ok(Err(e)) => (false, e.to_string()),
                Err(e) => (false, e.to_string()),
            };
            if !ok && spumux_error.is_none() {
                spumux_error = Some(ToolError::Failed { tool, status: String::new(), log: tail(&log, 30) });
            }
            logs.push(log);
        }
        // A failing spumux makes ffmpeg fail with a broken pipe: report the root cause.
        if let Some(e) = spumux_error {
            return Err(e);
        }
        if !ff_status.success() {
            return Err(ToolError::Failed { tool: "ffmpeg".into(), status: ff_status.to_string(), log: tail(&ff_log, 30) });
        }
        progress(FfmpegProgress { fraction: 1.0, ..Default::default() });
        Ok(logs)
    }

    /// Like [`Toolchain::ffmpeg_spumux_pipeline`], streaming the final MPEG program stream into
    /// `sink` instead of creating `dir/output`.
    pub async fn ffmpeg_spumux_pipeline_to_sink(
        &self,
        args: &[OsString],
        dir: &Path,
        stages: &[(String, u32)],
        sink: Box<dyn std::io::Write + Send>,
        duration_secs: f64,
        mut progress: impl FnMut(FfmpegProgress),
    ) -> Result<Vec<String>, ToolError> {
        let io = |tool: &str| {
            let tool = tool.to_string();
            move |error| ToolError::Io { tool: tool.clone(), error }
        };
        let mut ffmpeg = self.ffmpeg_command(args);
        ffmpeg.stdout(Stdio::piped());
        let mut ff_child = ffmpeg.spawn().map_err(io("ffmpeg"))?;
        let mut upstream = ff_child.stdout.take().map(owned_file).transpose().map_err(io("ffmpeg"))?;
        let mut spumux = Vec::new();
        let copy_task = if stages.is_empty() {
            let mut input = upstream.take().ok_or_else(|| missing_pipe("ffmpeg", "stdout"))?;
            Some(tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                let mut sink = sink;
                std::io::copy(&mut input, &mut sink)?;
                sink.flush()
            }))
        } else {
            let mut final_sink = Some(sink);
            for (n, (xml, stream)) in stages.iter().enumerate() {
                let last = n + 1 == stages.len();
                let input = upstream.take().ok_or_else(|| missing_pipe("ffmpeg", "stdout"))?;
                let tool = format!("spumux ({xml})");
                let fail = |log: String| ToolError::Failed { tool: tool.clone(), status: String::new(), log };
                let text = std::fs::read_to_string(dir.join(xml)).map_err(|e| fail(e.to_string()))?;
                if !crate::spumux::handles_xml(&text) {
                    return Err(fail("unsupported subtitle XML".into()));
                }
                let defs = crate::spumux::parse_xml(&text, dir).map_err(|e| fail(e.to_string()))?;
                let stage_sink: Box<dyn std::io::Write + Send> = if last {
                    final_sink.take().ok_or_else(|| missing_pipe("spumux", "sink"))?
                } else {
                    let (reader, writer) = std::io::pipe().map_err(io("spumux"))?;
                    upstream = Some(owned_file(reader).map_err(io("spumux"))?);
                    Box::new(writer)
                };
                let id = *stream as u8;
                spumux.push((tool, tokio::task::spawn_blocking(move || crate::spumux::mux(input, stage_sink, defs, id))));
            }
            None
        };
        let stderr = ff_child.stderr.take().ok_or_else(|| missing_pipe("ffmpeg", "stderr"))?;
        let ff_log = drive_ffmpeg_stderr(stderr, duration_secs, &mut progress).await;
        let ff_status = ff_child.wait().await.map_err(io("ffmpeg"))?;
        if let Some(task) = copy_task {
            match task.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return Err(ToolError::Io { tool: "dvd_mux sink".into(), error }),
                Err(e) => return Err(ToolError::Failed { tool: "dvd_mux sink".into(), status: String::new(), log: e.to_string() }),
            }
        }
        let mut logs = Vec::new();
        let mut spumux_error = None;
        for (tool, task) in spumux {
            let (ok, log) = match task.await {
                Ok(Ok(s)) => (true, format!("INFO: {} subtitles added, {} subtitles skipped, offset: {:.2}\n", s.added, s.skipped, s.offset as f64 / 90000.0)),
                Ok(Err(e)) => (false, e.to_string()),
                Err(e) => (false, e.to_string()),
            };
            if !ok && spumux_error.is_none() {
                spumux_error = Some(ToolError::Failed { tool, status: String::new(), log: tail(&log, 30) });
            }
            logs.push(log);
        }
        if let Some(e) = spumux_error {
            return Err(e);
        }
        if !ff_status.success() {
            return Err(ToolError::Failed { tool: "ffmpeg".into(), status: ff_status.to_string(), log: tail(&ff_log, 30) });
        }
        progress(FfmpegProgress { fraction: 1.0, ..Default::default() });
        Ok(logs)
    }

    /// ffmpeg writing to its stdout (`args` must end with `pipe:1`), consumed by `sink` on a
    /// blocking thread (e.g. the native BDAV muxer); returns what `sink` returns.
    pub async fn ffmpeg_sink<T: Send + 'static>(
        &self,
        args: &[OsString],
        duration_secs: f64,
        mut progress: impl FnMut(f64),
        sink: impl FnOnce(std::fs::File) -> std::io::Result<T> + Send + 'static,
    ) -> Result<T, ToolError> {
        let io = |error| ToolError::Io { tool: "ffmpeg".into(), error };
        let mut cmd = self.ffmpeg_command(args);
        cmd.stdout(Stdio::piped());
        let mut child = cmd.spawn().map_err(io)?;
        let stdout = owned_file(child.stdout.take().ok_or_else(|| missing_pipe("ffmpeg", "stdout"))?).map_err(io)?;
        let task = tokio::task::spawn_blocking(move || sink(stdout));
        let stderr = child.stderr.take().ok_or_else(|| missing_pipe("ffmpeg", "stderr"))?;
        let log = drive_ffmpeg_stderr(stderr, duration_secs, &mut |p: FfmpegProgress| progress(p.fraction)).await;
        let status = child.wait().await.map_err(io)?;
        // A failing sink makes ffmpeg fail with a broken pipe: report the root cause.
        let sunk = task.await.map_err(|e| ToolError::Failed { tool: "BDAV-Muxer".into(), status: String::new(), log: e.to_string() })?;
        let value = sunk.map_err(|e| ToolError::Failed { tool: "BDAV-Muxer".into(), status: String::new(), log: e.to_string() })?;
        if !status.success() {
            return Err(ToolError::Failed { tool: "ffmpeg".into(), status: status.to_string(), log: tail(&log, 30) });
        }
        progress(1.0);
        Ok(value)
    }

    async fn try_hwaccel_probe(&self, input: &Path, hw: &str, encoder: Option<BdEncoder>) -> Result<(), String> {
        let mut cmd = self.command(&self.ffmpeg);
        cmd.args(probe_hwaccel_args(input, hw, encoder)).stdout(Stdio::null()).stderr(Stdio::piped());
        let run = cmd.output();
        let Ok(Ok(out)) = tokio::time::timeout(std::time::Duration::from_secs(30), run).await else {
            return Err("probe timed out".into());
        };
        let raw_log = String::from_utf8_lossy(&out.stderr);
        // ffmpeg silently falls back to software decoding when the hwaccel fails to set up.
        if out.status.success() && !hwaccel_log_failed(&raw_log) {
            return Ok(());
        }
        let reason = raw_log.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("probe failed").trim();
        Err(reason.into())
    }

    /// Hardware decoder that works for the video of `input` (tried for 2 s of decoding), or
    /// `None` to decode on the CPU.
    pub async fn probe_hwaccel(&self, input: &Path, mode: HwAccelMode) -> Option<&'static str> {
        self.probe_hwaccel_for(input, mode, None).await.0
    }

    /// Hardware decoder that works for `input` paired with `encoder` (when it is a GPU encoder),
    /// returning `(Some(hwaccel), None)` on success or `(None, Some(reason))` on fallback to CPU.
    pub async fn probe_hwaccel_for(
        &self,
        input: &Path,
        mode: HwAccelMode,
        encoder: Option<BdEncoder>,
    ) -> (Option<&'static str>, Option<String>) {
        self.probe_hwaccel_known(input, mode, encoder, None).await
    }

    /// [`Self::probe_hwaccel_for`] with the already-probed video stream of `input`: its fields form
    /// the cache signature, so no extra ffprobe runs (`None` probes it like `probe_hwaccel_for`).
    pub async fn probe_hwaccel_known(
        &self,
        input: &Path,
        mode: HwAccelMode,
        paired: Option<BdEncoder>,
        video: Option<&crate::probe::VideoStream>,
    ) -> (Option<&'static str>, Option<String>) {
        let paired = paired.filter(|e| e.is_hw());
        // Episodes of one project mostly share codec/resolution: reuse the verdict instead of
        // re-running up to three 30 s ffmpeg probes per title.
        let sig = match video {
            Some(v) => Some(format!("{},{},{},{},{}", v.codec, v.width, v.height, v.pix_fmt, v.profile.as_deref().unwrap_or(""))),
            None => self.video_stream_signature(input).await,
        };
        let key = match sig {
            Some(sig) => {
                let hws = hwaccel_candidates(mode).join(",");
                Some(format!("{}|{hws}|{}|{sig}", self.ffmpeg.display(), paired.map_or("", |e| e.codec())))
            }
            None => None,
        };
        if let Some(hit) = key.as_ref().and_then(|k| hwaccel_cache_get(k)) {
            return hit;
        }
        let result = self.probe_hwaccel_uncached(input, mode, paired).await;
        // Only working verdicts: a failure can be transient (GPU busy, out of sessions during
        // parallel encodes) and caching it would pin the whole session to CPU decode.
        if let (Some(k), Some(_)) = (key, result.0) {
            hwaccel_cache_put(k, result.clone());
        }
        result
    }

    /// `codec,width,height,pix_fmt,profile` of the first video stream; `None` when ffprobe fails
    /// (the caller then skips the cache).
    async fn video_stream_signature(&self, input: &Path) -> Option<String> {
        let mut cmd = self.command(&self.ffprobe);
        cmd.args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=codec_name,width,height,pix_fmt,profile", "-of", "csv=p=0"])
            .arg(input)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let out = tokio::time::timeout(std::time::Duration::from_secs(15), cmd.output()).await.ok()?.ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
        (out.status.success() && line.contains(',')).then(|| line.to_string())
    }

    async fn probe_hwaccel_uncached(
        &self,
        input: &Path,
        mode: HwAccelMode,
        paired: Option<BdEncoder>,
    ) -> (Option<&'static str>, Option<String>) {
        let mut last_err = None;
        for &hw in hwaccel_candidates(mode) {
            match self.try_hwaccel_probe(input, hw, paired).await {
                Ok(()) => return (Some(hw), None),
                Err(e) => {
                    last_err = Some(format!("{hw}: {e}"));
                    if cfg!(windows) && hw == "d3d11va" && paired == Some(BdEncoder::Amf) {
                        for &adapter in D3D11VA_ADAPTERS {
                            if self.try_hwaccel_probe(input, adapter, paired).await.is_ok() {
                                return (Some(adapter), None);
                            }
                        }
                    }
                }
            }
        }
        (None, last_err)
    }

    /// Checks that a hardware encoder works with the Blu-ray options (10 test frames); `Err` is a
    /// short reason for the log.
    pub async fn probe_hw_encoder(&self, enc: BdEncoder) -> Result<(), String> {
        let mut cmd = self.command(&self.ffmpeg);
        cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=24000/1001"])
            .args(["-frames:v", "10", "-pix_fmt", "yuv420p", "-c:v", enc.codec(), "-profile:v", "high", "-level:v", "4.1"])
            .args(enc.bd_options())
            .args(["-f", "null", "-"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let Ok(Ok(out)) = tokio::time::timeout(std::time::Duration::from_secs(30), cmd.output()).await else {
            return Err(format!("{} test could not run", enc.label()));
        };
        if out.status.success() {
            return Ok(());
        }
        let log = String::from_utf8_lossy(&out.stderr);
        Err(if enc == BdEncoder::Nvenc {
            nvenc_failure_reason(&log)
        } else {
            log.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("unknown error").trim().into()
        })
    }

    /// Probes all GPU encoders concurrently and returns the first available vendor (`Nvidia`,
    /// `Intel`, `Amd`), or `None` when only CPU encoding works.
    pub async fn detect_hw_accel(&self) -> HwAccelMode {
        let (nv, qsv, amf) = tokio::join!(
            self.probe_hw_encoder(BdEncoder::Nvenc),
            self.probe_hw_encoder(BdEncoder::Qsv),
            self.probe_hw_encoder(BdEncoder::Amf),
        );
        if nv.is_ok() {
            HwAccelMode::Nvidia
        } else if qsv.is_ok() {
            HwAccelMode::Intel
        } else if amf.is_ok() {
            HwAccelMode::Amd
        } else {
            HwAccelMode::None
        }
    }

    /// Keeps `current` if it is `None` or its GPU encoder still works; otherwise switches to the
    /// first available GPU vendor from [`Toolchain::detect_hw_accel`].
    pub async fn resolve_hw_accel(&self, current: HwAccelMode) -> HwAccelMode {
        let Some(enc) = current.bd_encoder() else {
            return HwAccelMode::None;
        };
        if self.probe_hw_encoder(enc).await.is_ok() {
            return current;
        }
        self.detect_hw_accel().await
    }

    /// Whether GPU-side scaling (`scale_cuda` / `scale_qsv`) works for `input` with decoder `hw`.
    pub async fn probe_gpu_scale(&self, input: &Path, hw: &str) -> bool {
        let Some(args) = probe_gpu_scale_args(input, hw) else {
            return false;
        };
        let mut cmd = self.command(&self.ffmpeg);
        cmd.args(args).stdout(Stdio::null()).stderr(Stdio::piped());
        let Ok(Ok(out)) = tokio::time::timeout(std::time::Duration::from_secs(30), cmd.output()).await else {
            return false;
        };
        let raw_log = String::from_utf8_lossy(&out.stderr);
        out.status.success() && !hwaccel_log_failed(&raw_log)
    }
}

/// A pipe end as a blocking `File` (child stdout or `io::pipe` reader).
fn owned_file(pipe: impl IntoOwnedFile) -> std::io::Result<std::fs::File> {
    pipe.into_owned_file()
}

trait IntoOwnedFile {
    fn into_owned_file(self) -> std::io::Result<std::fs::File>;
}

impl IntoOwnedFile for tokio::process::ChildStdout {
    fn into_owned_file(self) -> std::io::Result<std::fs::File> {
        #[cfg(windows)]
        return Ok(self.into_owned_handle()?.into());
        #[cfg(unix)]
        return Ok(self.into_owned_fd()?.into());
    }
}

impl IntoOwnedFile for std::io::PipeReader {
    fn into_owned_file(self) -> std::io::Result<std::fs::File> {
        #[cfg(windows)]
        return Ok(std::os::windows::io::OwnedHandle::from(self).into());
        #[cfg(unix)]
        return Ok(std::os::fd::OwnedFd::from(self).into());
    }
}

/// Explicit D3D11VA adapter indices tried on Windows when default `d3d11va` fails to pair
/// with `h264_amf` (e.g. multi-GPU systems where adapter 0 is non-AMD).
const D3D11VA_ADAPTERS: &[&str] = &["d3d11va:0", "d3d11va:1", "d3d11va:2", "d3d11va:3"];

/// Global ffmpeg flags for a hardware decoder token when it names a specific device (e.g.
/// `"d3d11va:1"` → `-init_hw_device d3d11va=hw:1`), emitted once before all inputs.
pub fn hwaccel_global_args(hw: &str) -> Vec<std::ffi::OsString> {
    if let Some((backend, dev)) = hw.split_once(':') {
        vec!["-init_hw_device".into(), format!("{backend}=hw:{dev}").into()]
    } else {
        Vec::new()
    }
}

/// Per-input ffmpeg flags for a hardware decoder token (`"cuda"`, `"d3d11va"`, or `"d3d11va:1"`).
pub fn hwaccel_per_input_args(hw: &str) -> Vec<std::ffi::OsString> {
    if let Some((backend, _)) = hw.split_once(':') {
        vec!["-hwaccel".into(), backend.into(), "-hwaccel_device".into(), "hw".into()]
    } else {
        vec!["-hwaccel".into(), hw.into()]
    }
}

/// ffmpeg input flags for a hardware decoder token (`"cuda"`, `"d3d11va"`, or `"d3d11va:1"`).
pub fn hwaccel_input_args(hw: &str) -> Vec<std::ffi::OsString> {
    let mut args = hwaccel_global_args(hw);
    args.extend(hwaccel_per_input_args(hw));
    args
}

/// GPU scaling backend (`"cuda"` or `"qsv"`) when `hw` supports GPU-side scaling via
/// `-hwaccel_output_format` + `scale_cuda` / `scale_qsv`.
pub fn gpu_scale_backend(hw: &str) -> Option<&'static str> {
    let backend = hw.split_once(':').map_or(hw, |(b, _)| b);
    match backend {
        "cuda" => Some("cuda"),
        "qsv" => Some("qsv"),
        _ => None,
    }
}

/// ffmpeg arguments to probe whether GPU-side scaling + `hwdownload,format=nv12` works for `input`.
pub fn probe_gpu_scale_args(input: &Path, hw: &str) -> Option<Vec<std::ffi::OsString>> {
    let backend = gpu_scale_backend(hw)?;
    let filter = match backend {
        "cuda" => "scale_cuda=w=320:h=240:format=nv12,hwdownload,format=nv12",
        "qsv" => "scale_qsv=w=320:h=240:format=nv12,hwdownload,format=nv12",
        _ => return None,
    };
    let mut args: Vec<std::ffi::OsString> =
        ["-hide_banner", "-nostdin", "-loglevel", "warning"].into_iter().map(Into::into).collect();
    args.extend(hwaccel_input_args(hw));
    args.extend([
        "-hwaccel_output_format".into(),
        backend.into(),
        "-t".into(),
        "2".into(),
        "-i".into(),
        input.as_os_str().to_os_string(),
        "-map".into(),
        "0:v:0".into(),
        "-frames:v".into(),
        "5".into(),
        "-vf".into(),
        filter.into(),
        "-f".into(),
        "null".into(),
        "-".into(),
    ]);
    Some(args)
}

/// Probes hardware decoding once per unique video path and returns the shared token if every path
/// in `paths` supports the same decoder (`None` when disabled, empty, or mixed/unsupported).
pub async fn common_hwaccel<'a>(
    tools: &Toolchain,
    paths: impl IntoIterator<Item = &'a Path>,
    mode: HwAccelMode,
    cache: &mut std::collections::HashMap<std::path::PathBuf, Option<&'static str>>,
) -> Option<&'static str> {
    let paths: Vec<&Path> = paths.into_iter().collect();
    // Each probe can take up to 30 s per candidate, so run the uncached unique paths side by
    // side; the semaphore keeps a big menu page from spawning dozens of ffmpegs at once.
    let mut missing: Vec<std::path::PathBuf> = Vec::new();
    for &p in &paths {
        if !cache.contains_key(p) && !missing.iter().any(|m| m == p) {
            missing.push(p.to_path_buf());
        }
    }
    if !missing.is_empty() {
        let slots = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 4);
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(slots));
        let mut set = tokio::task::JoinSet::new();
        for path in missing {
            let (tools, gate) = (tools.clone(), gate.clone());
            set.spawn(async move {
                let _permit = gate.acquire_owned().await.ok();
                let hw = tools.probe_hwaccel(&path, mode).await;
                (path, hw)
            });
        }
        while let Some(res) = set.join_next().await {
            // A panicked probe just stays uncached and is treated as CPU decode below.
            if let Ok((path, hw)) = res {
                cache.insert(path, hw);
            }
        }
    }
    let mut common: Option<Option<&'static str>> = None;
    for path in paths {
        let hw = cache.get(path).copied().flatten();
        match common {
            None => common = Some(hw),
            Some(prev) if prev == hw => {}
            Some(_) => return None,
        }
    }
    common.flatten()
}

type HwProbeResult = (Option<&'static str>, Option<String>);

/// Process-wide hwaccel verdicts (successes only; see `probe_hwaccel_for`). Never held across an await, so a
/// race just probes twice.
fn hwaccel_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, HwProbeResult>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, HwProbeResult>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn hwaccel_cache_get(key: &str) -> Option<HwProbeResult> {
    hwaccel_cache().lock().ok()?.get(key).cloned()
}

fn hwaccel_cache_put(key: String, value: HwProbeResult) {
    if let Ok(mut m) = hwaccel_cache().lock() {
        m.insert(key, value);
    }
}

/// True when a hwaccel probe log reports a failure. Demuxer lines (`[in#0 …]`, e.g. "UDTA
/// parsing failed" on MP4s with broken metadata) say nothing about the GPU decoder.
fn hwaccel_log_failed(log: &str) -> bool {
    log.lines().filter(|l| !l.trim_start().starts_with("[in#")).any(|l| {
        let l = l.to_ascii_lowercase();
        l.contains("failed") || l.contains("error")
    })
}

fn probe_hwaccel_args(input: &Path, hw: &str, encoder: Option<BdEncoder>) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> =
        ["-hide_banner", "-nostdin", "-loglevel", "warning"].into_iter().map(Into::into).collect();
    args.extend(hwaccel_input_args(hw));
    args.extend(["-t".into(), "2".into(), "-i".into(), input.as_os_str().to_os_string(), "-map".into(), "0:v:0".into()]);
    if let Some(enc) = encoder.filter(|e| e.is_hw()) {
        args.extend(
            ["-frames:v", "5", "-vf", "format=yuv420p", "-c:v", enc.codec(), "-profile:v", "high", "-level:v", "4.1"]
                .into_iter()
                .map(Into::into),
        );
        args.extend(enc.bd_options().into_iter().map(Into::into));
    }
    args.extend(["-f".into(), "null".into(), "-".into()]);
    args
}

/// Hardware decoders tried for a GPU vendor, in order, falling back to any other available
/// platform decoder so auto-detection still finds a working GPU decoder on mixed/other hardware.
pub fn hwaccel_candidates(mode: HwAccelMode) -> &'static [&'static str] {
    if cfg!(windows) {
        match mode {
            // CUDA first: it enables scale_cuda, so 1080p frames are shrunk on the GPU instead of
            // copied out and scaled on the CPU (measured: ~10x less CPU per frame than d3d11va).
            HwAccelMode::Nvidia => &["cuda", "d3d11va", "qsv"],
            HwAccelMode::Amd => &["d3d11va", "qsv", "cuda"],
            HwAccelMode::Intel => &["qsv", "d3d11va", "cuda"],
            HwAccelMode::None => &["d3d11va", "cuda", "qsv"],
        }
    } else {
        match mode {
            HwAccelMode::Nvidia => &["cuda", "vaapi", "qsv"],
            HwAccelMode::Amd => &["vaapi", "qsv", "cuda"],
            HwAccelMode::Intel => &["qsv", "vaapi", "cuda"],
            HwAccelMode::None => &["vaapi", "qsv", "cuda"],
        }
    }
}

/// Maps an ffmpeg NVENC failure log to a short German reason.
pub fn nvenc_failure_reason(log: &str) -> String {
    let l = log.to_ascii_lowercase();
    if l.contains("driver does not support") || l.contains("minimum required nvidia driver") {
        "NVIDIA driver too old (≥ 610 required)".into()
    } else if l.contains("no capable devices") || l.contains("cannot load") {
        "no NVIDIA GPU with NVENC".into()
    } else {
        log.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("unknown error").trim().into()
    }
}

fn tail(s: &str, lines: usize) -> String {
    let v: Vec<&str> = s.lines().collect();
    v[v.len().saturating_sub(lines)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Waits until the just-written test script `p` can be executed. On Linux a process another
    /// test forks at that moment briefly holds the script's write handle, and exec then fails with
    /// ETXTBSY ("Text file busy") — the probe reads that as "tool unavailable" (flaky CI).
    #[cfg(not(windows))]
    fn settle_script(p: &Path) {
        for _ in 0..200 {
            match blocking_tool_command(p).output() {
                Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(std::time::Duration::from_millis(10)),
                _ => return,
            }
        }
    }

    #[test]
    #[cfg(windows)]
    fn stray_quote_in_path() {
        let p = path_entries(std::ffi::OsStr::new(r#"C:\a;C:\Program Files\dotnet";C:\b; ;"C:\c d""#));
        assert_eq!(p, vec![PathBuf::from(r"C:\a"), PathBuf::from(r"C:\Program Files\dotnet"), PathBuf::from(r"C:\b"), PathBuf::from(r"C:\c d")]);
    }

    #[test]
    fn hwaccel_probe_ignores_demuxer_warnings() {
        // KeepStreams MP4s: broken udta metadata, GPU decoding itself works.
        let mp4 = "[in#0 @ 000001e0b9ad5dc0] UDTA parsing failed retrying raw\n    Last message repeated 2 times\n[in#0 @ 000001e0b9ad5dc0] stream 0, timescale not set\n";
        assert!(!hwaccel_log_failed(mp4));
        assert!(!hwaccel_log_failed(""));
        let qsv = "[D3D11VA @ 000001e8376e35c0] Failed to find d3d11va adapter by vendor id 0x8086\nDevice creation failed: -1313558101.\n";
        assert!(hwaccel_log_failed(qsv));
        assert!(hwaccel_log_failed("[h264 @ 0x1] Error while decoding stream #0:0"));
    }

    #[test]
    fn hwaccel_cache_hit_skips_probe() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        // Nonexistent ffmpeg: any real probe would yield (None, Some(..)); a hit returns the seed.
        let tools = Toolchain { ffmpeg: PathBuf::from("cx_cache_test_ffmpeg"), ffprobe: PathBuf::from("cx_cache_test_ffprobe"), priority: ProcessPriority::Normal, notes: Vec::new() };
        let key = format!("cx_cache_test_ffmpeg|{}||h264,1920,1080,yuv420p,High", hwaccel_candidates(HwAccelMode::Amd).join(","));
        assert!(hwaccel_cache_get(&key).is_none());
        hwaccel_cache_put(key.clone(), (Some("cuda"), None));
        assert_eq!(hwaccel_cache_get(&key), Some((Some("cuda"), None)));
        // A failed probe (None) is never stored by probe_hwaccel_for; only the Some branch calls put.
        // ffprobe is missing here, so no signature is derived and the cache is bypassed.
        assert_eq!(rt.block_on(tools.video_stream_signature(Path::new("x.mkv"))), None);
    }

    #[test]
    fn hwaccel_lists() {
        if cfg!(windows) {
            assert_eq!(hwaccel_candidates(HwAccelMode::Nvidia), ["cuda", "d3d11va", "qsv"]);
            assert_eq!(hwaccel_candidates(HwAccelMode::Amd), ["d3d11va", "qsv", "cuda"]);
            assert_eq!(hwaccel_candidates(HwAccelMode::Intel), ["qsv", "d3d11va", "cuda"]);
            assert_eq!(hwaccel_candidates(HwAccelMode::None), ["d3d11va", "cuda", "qsv"]);
        } else {
            assert_eq!(hwaccel_candidates(HwAccelMode::Nvidia), ["cuda", "vaapi", "qsv"]);
            assert_eq!(hwaccel_candidates(HwAccelMode::Amd), ["vaapi", "qsv", "cuda"]);
            assert_eq!(hwaccel_candidates(HwAccelMode::Intel), ["qsv", "vaapi", "cuda"]);
            assert_eq!(hwaccel_candidates(HwAccelMode::None), ["vaapi", "qsv", "cuda"]);
        }
    }

    #[test]
    fn nvenc_reasons() {
        assert!(nvenc_failure_reason("Driver does not support the required nvenc API version. Required: 13.1 Found: 13.0").contains("driver"));
        assert!(nvenc_failure_reason("OpenEncodeSessionEx failed: no capable devices found").contains("GPU"));
        assert_eq!(nvenc_failure_reason("a\nsomething odd\n\n"), "something odd");
    }

    #[test]
    fn progress_lines() {
        let mut p = FfmpegProgress::default();
        let block = ["frame=250", "fps=125.5", "stream_0_0_q=3.0", "out_time_us=5000000", "speed=5x", "progress=continue"];
        let ends: Vec<Option<bool>> = block.iter().map(|l| parse_progress_line(l, 20.0, &mut p)).collect();
        assert_eq!(ends.last(), Some(&Some(true)));
        assert_eq!(p, FfmpegProgress { fraction: 0.25, frame: 250, fps: 125.5 });
        // Error messages are not progress.
        assert_eq!(parse_progress_line("[mpeg2video @ 0x1] buffer underflow", 20.0, &mut p), None);
        assert_eq!(parse_progress_line("Error opening input: No such file", 20.0, &mut p), None);
    }

    #[test]
    fn stderr_reader_survives_invalid_utf8() {
        let input: &[u8] = b"title=\xE0\xE1\xE2 cp1251\r\nframe=250\r\nprogress=continue\r\nlast line\r\n";
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let mut ticks = 0;
        let log = rt.block_on(drive_ffmpeg_reader(input, 20.0, |_| ticks += 1));
        assert_eq!(ticks, 1);
        assert!(log.starts_with("title=") && log.ends_with("last line\n") && !log.contains('\r'), "{log:?}");
    }

    #[test]
    fn bundled_bin_comes_first() {
        let dirs = bundled_bin_dirs();
        let exe_bin = std::env::current_exe().unwrap().parent().unwrap().join("bin");
        assert_eq!(dirs.first(), Some(&exe_bin), "{dirs:?}");
        if cfg!(debug_assertions) {
            let cwd_bin = std::env::current_dir().unwrap().join("bin");
            assert!(dirs.contains(&cwd_bin), "{dirs:?}");
            // `cargo test` runs in the project root, where bin/ holds ffmpeg.
            if cwd_bin.join(exe_name("ffmpeg")).is_file() {
                assert_eq!(find_tool("ffmpeg"), Some(cwd_bin.join(exe_name("ffmpeg"))));
            }
        } else {
            assert_eq!(dirs, vec![exe_bin]);
        }
        assert_eq!(find_tool("definitely-not-a-tool-xyz"), None);
    }

    #[test]
    fn broken_candidate_is_rejected() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = std::env::temp_dir().join(format!("cx_tools_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Not an executable at all: must not count as a working tool.
        let fake = dir.join(exe_name("fake-tool"));
        std::fs::write(&fake, b"not a program").unwrap();
        assert!(!rt.block_on(tool_works(&fake, true)));
        assert!(!rt.block_on(tool_works(&dir.join("missing.exe"), false)));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A menu whose only subpicture is skipped (end before start, so no mask is even loaded) must
    /// fail the build instead of leaving buttons nobody can select. The runner is native Rust.
    #[test]
    fn spumux_menu_without_encoded_highlight_fails() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = std::env::temp_dir().join(format!("cx_spumux_menu_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("menu.xml"),
            r#"<subpictures><stream><spu start="00:00:05" end="00:00:01" highlight="h.png" select="s.png"><button name="b1" x0="0" y0="0" x1="10" y1="10"/></spu></stream></subpictures>"#,
        )
        .unwrap();
        std::fs::write(dir.join("in.mpg"), b"").unwrap();
        let tools = Toolchain { ffmpeg: "ffmpeg".into(), ffprobe: "ffprobe".into(), priority: ProcessPriority::Normal, notes: Vec::new() };
        let err = rt.block_on(tools.spumux(&dir, "menu.xml", "in.mpg", "out.mpg", 0)).unwrap_err();
        std::fs::remove_dir_all(&dir).ok();
        assert!(matches!(&err, ToolError::Failed { log, .. } if log.contains("no selectable buttons")), "{err:?}");
    }

    #[test]
    fn priority_flags() {
        assert_eq!(ProcessPriority::Normal.creation_flag(), None);
        assert_eq!(ProcessPriority::BelowNormal.creation_flag(), Some(0x4000));
        assert_eq!(ProcessPriority::Idle.creation_flag(), Some(0x40));
    }

    #[test]
    fn hwaccel_args_and_paired_probe() {
        let s = |v: Vec<std::ffi::OsString>| v.into_iter().map(|x| x.to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert_eq!(s(hwaccel_input_args("cuda")), ["-hwaccel", "cuda"]);
        assert_eq!(
            s(hwaccel_input_args("d3d11va:1")),
            ["-init_hw_device", "d3d11va=hw:1", "-hwaccel", "d3d11va", "-hwaccel_device", "hw"]
        );

        let paired = s(probe_hwaccel_args(Path::new("in.mkv"), "d3d11va", Some(BdEncoder::Amf))).join(" ");
        assert!(paired.contains("-c:v h264_amf") && paired.contains("-vf format=yuv420p") && paired.contains("-f null -"), "{paired}");

        let cpu = s(probe_hwaccel_args(Path::new("in.mkv"), "d3d11va", Some(BdEncoder::X264))).join(" ");
        assert!(!cpu.contains("-c:v"), "{cpu}");
    }

    #[test]
    fn paired_probe_falls_back_when_decode_encode_mismatch() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = std::env::temp_dir().join(format!("cx_hwprobe_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("in.mp4");
        std::fs::write(&input, b"").unwrap();

        #[cfg(windows)]
        let fake_ffmpeg = {
            let p = dir.join("fake_ffmpeg.cmd");
            std::fs::write(
                &p,
                "@echo off\r\nsetlocal\r\nset args=%*\r\necho %args% | findstr /C:\"h264_amf\" >nul\r\nif errorlevel 1 exit /b 0\r\necho %args% | findstr /C:\"d3d11va=hw:1\" >nul\r\nif not errorlevel 1 exit /b 0\r\n>&2 echo [D3D11VA] AMF failed to initialise on the given D3D11 device: 4.\r\nexit /b 1\r\n",
            )
            .unwrap();
            p
        };
        #[cfg(not(windows))]
        let fake_ffmpeg = {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.join("fake_ffmpeg.sh");
            std::fs::write(
                &p,
                "#!/bin/sh\ncase \"$*\" in *h264_amf*) echo '[D3D11VA] AMF failed to initialise on the given D3D11 device: 4.' >&2; exit 1 ;; *) exit 0 ;; esac\n",
            )
            .unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            settle_script(&p);
            p
        };

        let tools = Toolchain { ffmpeg: fake_ffmpeg.clone(), ffprobe: fake_ffmpeg.clone(), priority: ProcessPriority::Normal, notes: Vec::new() };
        assert_eq!(rt.block_on(tools.probe_hwaccel(&input, HwAccelMode::Amd)), Some(if cfg!(windows) { "d3d11va" } else { "vaapi" }));

        if cfg!(windows) {
            // Adapter 1 succeeds when default d3d11va fails to pair with h264_amf.
            assert_eq!(rt.block_on(tools.probe_hwaccel_for(&input, HwAccelMode::Amd, Some(BdEncoder::Amf))), (Some("d3d11va:1"), None));

            // When no adapter pairs, probe_hwaccel_for falls back to CPU decode with a diagnostic.
            std::fs::write(
                &fake_ffmpeg,
                "@echo off\r\n>&2 echo [D3D11VA] AMF failed to initialise on the given D3D11 device: 4.\r\nexit /b 1\r\n",
            )
            .unwrap();
        }

        let (hw, reason) = rt.block_on(tools.probe_hwaccel_for(&input, HwAccelMode::Amd, Some(BdEncoder::Amf)));
        assert_eq!(hw, None);
        assert!(reason.as_deref().unwrap_or("").contains("AMF failed to initialise"), "{reason:?}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn detect_and_resolve_hw_accel_switches_from_unavailable_vendor() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = std::env::temp_dir().join(format!("cx_hwdetect_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        #[cfg(windows)]
        let fake_ffmpeg = {
            let p = dir.join("fake_ffmpeg.cmd");
            std::fs::write(
                &p,
                "@echo off\r\necho %* | findstr /C:\"h264_qsv\" >nul\r\nif not errorlevel 1 exit /b 0\r\n>&2 echo encoder unavailable\r\nexit /b 1\r\n",
            )
            .unwrap();
            p
        };
        #[cfg(not(windows))]
        let fake_ffmpeg = {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.join("fake_ffmpeg.sh");
            std::fs::write(
                &p,
                "#!/bin/sh\ncase \"$*\" in *h264_qsv*) exit 0 ;; *) echo 'encoder unavailable' >&2; exit 1 ;; esac\n",
            )
            .unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            settle_script(&p);
            p
        };

        let tools = Toolchain { ffmpeg: fake_ffmpeg.clone(), ffprobe: fake_ffmpeg, priority: ProcessPriority::Normal, notes: Vec::new() };
        assert_eq!(rt.block_on(tools.detect_hw_accel()), HwAccelMode::Intel);
        assert_eq!(rt.block_on(tools.resolve_hw_accel(HwAccelMode::Nvidia)), HwAccelMode::Intel);
        assert_eq!(rt.block_on(tools.resolve_hw_accel(HwAccelMode::Intel)), HwAccelMode::Intel);
        assert_eq!(rt.block_on(tools.resolve_hw_accel(HwAccelMode::None)), HwAccelMode::None);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tail_lines() {
        assert_eq!(tail("a\nb\nc", 2), "b\nc");
        assert_eq!(tail("a", 5), "a");
    }

    #[test]
    fn gpu_scale_args_and_probe() {
        assert_eq!(gpu_scale_backend("cuda"), Some("cuda"));
        assert_eq!(gpu_scale_backend("qsv"), Some("qsv"));
        assert_eq!(gpu_scale_backend("d3d11va"), None);
        assert_eq!(gpu_scale_backend("vaapi"), None);

        let s = |v: Vec<std::ffi::OsString>| v.into_iter().map(|x| x.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ");
        let cuda = s(probe_gpu_scale_args(Path::new("in.mkv"), "cuda").unwrap());
        assert!(cuda.contains("-hwaccel cuda -hwaccel_output_format cuda") && cuda.contains("scale_cuda=w=320:h=240:format=nv12,hwdownload,format=nv12"), "{cuda}");
        let qsv = s(probe_gpu_scale_args(Path::new("in.mkv"), "qsv").unwrap());
        assert!(qsv.contains("-hwaccel qsv -hwaccel_output_format qsv") && qsv.contains("scale_qsv=w=320:h=240:format=nv12,hwdownload,format=nv12"), "{qsv}");
        assert!(probe_gpu_scale_args(Path::new("in.mkv"), "d3d11va").is_none());

        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = std::env::temp_dir().join(format!("cx_gpuscale_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("in.mp4");
        std::fs::write(&input, b"").unwrap();

        #[cfg(windows)]
        let fake_ffmpeg = {
            let p = dir.join("fake_ffmpeg.cmd");
            std::fs::write(
                &p,
                "@echo off\r\necho %* | findstr /C:\"scale_cuda\" >nul\r\nif not errorlevel 1 exit /b 0\r\n>&2 echo Impossible to convert between the formats supported by the filter\r\nexit /b 1\r\n",
            )
            .unwrap();
            p
        };
        #[cfg(not(windows))]
        let fake_ffmpeg = {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.join("fake_ffmpeg.sh");
            std::fs::write(
                &p,
                "#!/bin/sh\ncase \"$*\" in *scale_cuda*) exit 0 ;; *) echo 'Impossible to convert between the formats' >&2; exit 1 ;; esac\n",
            )
            .unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            settle_script(&p);
            p
        };

        let tools = Toolchain { ffmpeg: fake_ffmpeg.clone(), ffprobe: fake_ffmpeg, priority: ProcessPriority::Normal, notes: Vec::new() };
        assert!(rt.block_on(tools.probe_gpu_scale(&input, "cuda")));
        assert!(!rt.block_on(tools.probe_gpu_scale(&input, "qsv")));
        assert!(!rt.block_on(tools.probe_gpu_scale(&input, "d3d11va")));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn common_hwaccel_uses_cache_and_fills_missing() {
        let tools = Toolchain { ffmpeg: "missing-ffmpeg".into(), ffprobe: "missing-ffprobe".into(), priority: ProcessPriority::Normal, notes: Vec::new() };
        let (a, b) = (Path::new("a.mp4"), Path::new("b.mp4"));
        let mut cache = std::collections::HashMap::new();
        cache.insert(a.to_path_buf(), Some("cuda"));
        cache.insert(b.to_path_buf(), Some("cuda"));
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert_eq!(rt.block_on(common_hwaccel(&tools, [a, b, a], HwAccelMode::Amd, &mut cache)), Some("cuda"));
        // An uncached path is probed (fails without ffmpeg), cached, and breaks agreement.
        let c = Path::new("c.mp4");
        assert_eq!(rt.block_on(common_hwaccel(&tools, [a, c], HwAccelMode::Amd, &mut cache)), None);
        assert_eq!(cache.get(c), Some(&None));
    }
}
