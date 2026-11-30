//! End-to-end: generate two short clips with ffmpeg, build a DVD5 and check the VIDEO_TS.
//! Skipped (with a message) when ffmpeg/dvdauthor or the ConvertX templates are missing.

use std::path::{Path, PathBuf};
use std::process::Command;

use musadvd::calculator::DiscType;
use musadvd::encoder::{DvdVideoMode, MenuAudio};
use musadvd::dvd::{self, BuildOptions, BuildPhase, Event, StreamSelection};
use musadvd::layout::CustomLayout;
use musadvd::menu::UiLang;
use musadvd::tools::Toolchain;

const TEMPLATE: &str =
    r"C:\ProgramData\VSO\ConvertXToDVD\7\Templates\Open Style\10_TitlesPerPageNoRoot.ini";

fn ffmpeg(tools: &Toolchain, args: &[&str]) {
    let st = Command::new(&tools.ffmpeg).args(["-hide_banner", "-loglevel", "error", "-y"]).args(args).status().unwrap();
    assert!(st.success(), "ffmpeg {args:?}");
}

/// Stream codec names of a VOB, in order.
fn codecs(tools: &Toolchain, vob: &Path) -> Vec<String> {
    let out = Command::new(&tools.ffprobe)
        .args(["-v", "error", "-show_entries", "stream=codec_name", "-of", "csv=p=0"])
        .arg(vob)
        .output()
        .unwrap();
    // ffprobe may append an empty side-data column ("mpeg2video,").
    String::from_utf8_lossy(&out.stdout).lines().map(|l| l.trim().trim_end_matches(',').to_string()).collect()
}

#[test]
fn builds_dvd_with_submenus() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let tools = match rt.block_on(Toolchain::detect()) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("skipping: {e}");
            return;
        }
    };
    // With the bundled native builds present, they must win over anything on PATH.
    let bin = std::env::current_dir().unwrap().join("bin");
    if bin.join("ffmpeg.exe").is_file() {
        assert_eq!(tools.ffmpeg, bin.join("ffmpeg.exe"));
    }
    if !Path::new(TEMPLATE).is_file() {
        eprintln!("skipping: {TEMPLATE} not found");
        return;
    }

    let dir = std::env::temp_dir().join(format!("cx_build_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let s = |p: &Path| p.to_string_lossy().into_owned();

    // Clip 1: 16:9, 5.1 German + stereo English, German SRT, 3 chapters.
    std::fs::write(dir.join("de.srt"), "1\n00:00:01,000 --> 00:00:03,000\nHallo Ä Ö Ü\n").unwrap();
    std::fs::write(
        dir.join("meta.txt"),
        ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=2000\ntitle=Eins\n\
         [CHAPTER]\nTIMEBASE=1/1000\nSTART=2000\nEND=4000\ntitle=Zwei\n\
         [CHAPTER]\nTIMEBASE=1/1000\nSTART=4000\nEND=6000\ntitle=Drei\n",
    )
    .unwrap();
    let clip1 = dir.join("clip one.mkv");
    ffmpeg(&tools, &[
        "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30:duration=6",
        "-f", "lavfi", "-i", "sine=f=440:duration=6,aformat=channel_layouts=5.1",
        "-f", "lavfi", "-i", "sine=f=880:duration=6",
        "-i", &s(&dir.join("de.srt")), "-i", &s(&dir.join("meta.txt")),
        "-map", "0", "-map", "1", "-map", "2", "-map", "3", "-map_chapters", "4",
        "-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac", "-c:s", "srt",
        "-metadata:s:a:0", "language=ger", "-metadata:s:a:1", "language=eng", "-metadata:s:s:0", "language=ger",
        &s(&clip1),
    ]);
    // Clip 2: 4:3, mono, no chapters.
    let clip2 = dir.join("clip2.mp4");
    ffmpeg(&tools, &[
        "-f", "lavfi", "-i", "smptebars=size=640x480:rate=25:duration=4",
        "-f", "lavfi", "-i", "sine=f=330:duration=4",
        "-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac", &s(&clip2),
    ]);

    let out = dir.join("out");
    let opts = BuildOptions {
        inputs: vec![clip1, clip2],
        disc: DiscType::Dvd5,
        template: PathBuf::from(TEMPLATE),
        output: out.clone(),
        audio_langs: vec![],
        subtitle_langs: vec![],
        no_subtitles: false,
        chapters: dvd::ChapterSettings { interval_secs: 300.0, ..Default::default() },
        menu_title: Some("Test".into()),
        ui_lang: UiLang::DE,
        keep_work: false,
        two_pass: false,
        motion_menu: false,
        motion_duration: None,
        motion_audio: MenuAudio::TitleAudio,
        selections: vec![],
        parallel_jobs: None,
        ..Default::default()
    };
    let mut events = Vec::new();
    let report = rt
        .block_on(dvd::build_dvd(&opts, &mut |e: Event| events.push(e)))
        .unwrap_or_else(|e| panic!("build failed: {e}"));

    // Structure: VMGM + two titlesets with menus.
    let vts = &report.video_ts;
    for f in ["VIDEO_TS.IFO", "VIDEO_TS.BUP", "VIDEO_TS.VOB", "VTS_01_0.IFO", "VTS_01_0.VOB", "VTS_01_1.VOB", "VTS_02_0.IFO", "VTS_02_1.VOB"] {
        assert!(vts.join(f).is_file(), "{f} missing");
    }
    assert!(report.size_mb > 1.0 && report.size_mb < report.target_mb as f64);

    // Title 1: video, two AC-3 tracks, one subpicture stream; title 2: video + one AC-3.
    let c1 = codecs(&tools, &vts.join("VTS_01_1.VOB"));
    assert_eq!(c1.iter().filter(|c| *c == "mpeg2video").count(), 1, "{c1:?}");
    assert_eq!(c1.iter().filter(|c| *c == "ac3").count(), 2, "{c1:?}");
    assert_eq!(c1.iter().filter(|c| *c == "dvd_subtitle").count(), 1, "{c1:?}");
    let c2 = codecs(&tools, &vts.join("VTS_02_1.VOB"));
    assert_eq!(c2.iter().filter(|c| *c == "ac3").count(), 1, "{c2:?}");

    assert_eq!(report.titles[0].aspect.as_str(), "16:9");
    assert_eq!(report.titles[1].aspect.as_str(), "4:3");
    assert_eq!(report.titles[0].chapters, 3);
    assert_eq!(report.titles[0].audio, vec!["Deutsch (5.1)", "Englisch (Stereo)"]);

    // Menus: main + title 1 (root, chapters, settings) + title 2 (root only: 1 chapter, 1 track).
    assert_eq!(report.menu_pages, 1 + 3 + 1);
    let xml = &report.authoring_xml;
    assert!(xml.contains("jump titleset 1 menu;"));
    assert!(xml.contains("g1 = 0; jump title 1 chapter 3;"));
    assert!(xml.contains("audio = 1; jump menu 3;"));
    assert!(xml.contains("subtitle = 64; jump menu 3;"));
    assert!(xml.contains("jump vmgm menu 1;"));
    // The project folder is named after the menu title ("Test").
    assert!(xml.contains("<!-- titleset 1: clip one -->"));
    assert_eq!(report.project_dir, out.join("Test"));
    assert_eq!(report.video_ts, out.join("Test").join("VIDEO_TS"));
    // The work directory (intermediate MPEGs, menu PNGs, logs) is removed after the build.
    assert!(report.work_dir.is_none());
    assert!(!has_work_dir(&out));
    assert_eq!(
        std::fs::read_dir(&out).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name()).collect::<Vec<_>>(),
        vec![std::ffi::OsString::from("Test")],
        "only the project folder is left"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// Two merged inputs are one title: a single titleset whose only PGC plays both VOBs.
#[test]
fn merged_inputs_share_one_titleset() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let Ok(tools) = rt.block_on(Toolchain::detect()) else {
        eprintln!("skipping: tools missing");
        return;
    };
    if !Path::new(TEMPLATE).is_file() {
        eprintln!("skipping: {TEMPLATE} not found");
        return;
    }
    let dir = std::env::temp_dir().join(format!("cx_merge_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let clip = |name: &str, size: &str, secs: u32| {
        let path = dir.join(name);
        ffmpeg(&tools, &[
            "-f", "lavfi", "-i", &format!("testsrc2=size={size}:rate=25:duration={secs}"),
            "-f", "lavfi", "-i", &format!("sine=f=440:duration={secs}"),
            "-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac", path.to_str().unwrap(),
        ]);
        path
    };
    let inputs = vec![clip("a.mkv", "640x360", 3), clip("b.mkv", "640x480", 3)];
    // One job streams both members into the VOBs in order; with more job slots than titlesets
    // every member is its own job writing an `.mpg` that authoring muxes.
    for (mode, jobs) in [("streamed", Some(1)), ("parallel", None)] {
        let opts = BuildOptions {
            inputs: inputs.clone(),
            disc: DiscType::Dvd5,
            template: PathBuf::from(TEMPLATE),
            output: dir.join(mode),
            parallel_jobs: jobs,
            chapters: dvd::ChapterSettings { interval_secs: 300.0, ..Default::default() },
            selections: vec![StreamSelection::default(), StreamSelection { merge_with_previous: true, ..Default::default() }],
            ..Default::default()
        };
        let report = rt.block_on(dvd::build_dvd(&opts, &mut |_| {})).unwrap_or_else(|e| panic!("{mode}: build failed: {e}"));
        let vts = &report.video_ts;
        let vob = std::fs::metadata(vts.join("VTS_01_1.VOB")).map(|m| m.len()).unwrap_or(0);
        assert!(vob > 500_000, "{mode}: both members are in the VOB ({vob} bytes)");
        let extra: Vec<_> = std::fs::read_dir(vts).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("VTS_02_")).collect();
        assert!(extra.is_empty(), "{mode}: a merged group must not create a second titleset: {extra:?}");
        let xml = &report.authoring_xml;
        assert_eq!(xml.matches("<titleset>").count(), 1);
        let titles = &xml[xml.find("<titles>").unwrap()..xml.find("</titles>").unwrap()];
        assert_eq!(titles.matches("<pgc>").count(), 1, "{mode}: one title PGC");
        assert_eq!(xml.matches(r#"<vob file="title_"#).count(), 2, "{xml}");
        // Both members were encoded in the first member's 16:9 aspect.
        assert!(report.titles.iter().all(|t| t.aspect.as_str() == "16:9"));
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// True if the output directory still holds a `<project>.musadvd-work` folder.
fn has_work_dir(out: &std::path::Path) -> bool {
    std::fs::read_dir(out).unwrap().filter_map(|e| e.ok()).any(|e| e.file_name().to_string_lossy().ends_with(".musadvd-work"))
}

fn simple_custom_layout(titles: usize) -> CustomLayout {
    let elements: Vec<String> = (1..=titles)
        .map(|n| {
            format!(
                r#"{{"type":"text","text":"Title {n}","x":40,"y":{y},"w":300,"h":44,"action":{{"type":"playTitle","title":{n}}}}}"#,
                y = 100 + (n - 1) * 60
            )
        })
        .collect();
    let json = format!(
        r##"{{"version":1,"canvas":{{"width":720,"height":576}},"menus":[{{"id":"main","name":"Main","role":"title","background":{{"color":"#101820"}},"elements":[{}]}}]}}"##,
        elements.join(",")
    );
    CustomLayout::from_json(&json).unwrap()
}

#[test]
fn dvd_video_auto_copies_compliant_mpeg2_with_subtitles_and_reencodes_h264() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let tools = match rt.block_on(Toolchain::detect()) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("skipping: {e}");
            return;
        }
    };
    let dir = std::env::temp_dir().join(format!("cx_dvd_copy_auto_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let s = |p: &Path| p.to_string_lossy().into_owned();

    std::fs::write(dir.join("sub.srt"), "1\n00:00:00,500 --> 00:00:02,500\nCopied MPEG-2 subtitle\n").unwrap();
    let mpeg2_clip = dir.join("native.mkv");
    ffmpeg(&tools, &[
        "-f", "lavfi", "-i", "testsrc2=size=720x576:rate=25:duration=4",
        "-f", "lavfi", "-i", "sine=f=440:duration=4",
        "-i", &s(&dir.join("sub.srt")),
        "-map", "0", "-map", "1", "-map", "2",
        "-c:v", "mpeg2video", "-pix_fmt", "yuv420p", "-b:v", "3000k", "-maxrate", "8000k", "-bufsize", "1835k",
        "-g", "12", "-bf", "2", "-aspect", "16:9",
        "-c:a", "ac3", "-b:a", "192k", "-ar", "48000",
        "-c:s", "srt",
        &s(&mpeg2_clip),
    ]);
    let h264_clip = dir.join("reencode.mp4");
    ffmpeg(&tools, &[
        "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=25:duration=4",
        "-f", "lavfi", "-i", "sine=f=330:duration=4",
        "-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac",
        &s(&h264_clip),
    ]);

    let opts = BuildOptions {
        inputs: vec![mpeg2_clip, h264_clip],
        disc: DiscType::Dvd5,
        custom_layout: Some(simple_custom_layout(2)),
        output: dir.join("out"),
        ui_lang: UiLang::EN,
        two_pass: true,
        dvd_video: DvdVideoMode::Auto,
        chapters: dvd::ChapterSettings { interval_secs: 300.0, ..Default::default() },
        ..Default::default()
    };
    let mut steps = Vec::new();
    let mut warns = Vec::new();
    let report = rt
        .block_on(dvd::build_dvd(&opts, &mut |e: Event| match e {
            Event::Step(msg) => steps.push(msg),
            Event::Warning(msg) => warns.push(msg),
            _ => {}
        }))
        .unwrap_or_else(|e| panic!("build failed: {e}"));

    assert!(
        steps.iter().any(|m| m.contains("native:") && m.contains("copied unchanged")),
        "expected copy step in {steps:?}"
    );
    assert!(
        warns.iter().any(|m| m.contains("reencode:") && m.contains("re-encoded") && m.contains("MPEG-2")),
        "expected fallback warning in {warns:?}"
    );

    let vts = &report.video_ts;
    for f in ["VIDEO_TS.IFO", "VIDEO_TS.VOB", "VTS_01_0.IFO", "VTS_01_1.VOB", "VTS_02_0.IFO", "VTS_02_1.VOB"] {
        assert!(vts.join(f).is_file(), "{f} missing");
    }
    let c1 = codecs(&tools, &vts.join("VTS_01_1.VOB"));
    assert_eq!(c1.iter().filter(|c| *c == "mpeg2video").count(), 1, "{c1:?}");
    assert_eq!(c1.iter().filter(|c| *c == "ac3").count(), 1, "{c1:?}");
    assert_eq!(c1.iter().filter(|c| *c == "dvd_subtitle").count(), 1, "{c1:?}");

    let c2 = codecs(&tools, &vts.join("VTS_02_1.VOB"));
    assert_eq!(c2.iter().filter(|c| *c == "mpeg2video").count(), 1, "{c2:?}");
    assert_eq!(c2.iter().filter(|c| *c == "ac3").count(), 1, "{c2:?}");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn dvd_video_strict_fails_before_encoding_on_non_compliant_source() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let tools = match rt.block_on(Toolchain::detect()) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("skipping: {e}");
            return;
        }
    };
    let dir = std::env::temp_dir().join(format!("cx_dvd_copy_strict_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let clip = dir.join("h264.mp4");
    ffmpeg(&tools, &[
        "-f", "lavfi", "-i", "testsrc2=size=720x576:rate=25:duration=2",
        "-f", "lavfi", "-i", "sine=f=440:duration=2",
        "-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac",
        clip.to_str().unwrap(),
    ]);

    let opts = BuildOptions {
        inputs: vec![clip],
        disc: DiscType::Dvd5,
        custom_layout: Some(simple_custom_layout(1)),
        output: dir.join("out"),
        ui_lang: UiLang::EN,
        dvd_video: DvdVideoMode::Strict,
        ..Default::default()
    };
    let mut phases = Vec::new();
    let err = rt
        .block_on(dvd::build_dvd(&opts, &mut |e: Event| {
            if let Event::Phase(p) = e {
                phases.push(p);
            }
        }))
        .unwrap_err()
        .to_string();

    assert!(err.contains("cannot be copied") && err.contains("MPEG-2"), "{err}");
    assert!(!phases.iter().any(|p| matches!(p, BuildPhase::Menus | BuildPhase::MenuEncoding | BuildPhase::Encoding { .. })), "{phases:?}");

    std::fs::remove_dir_all(&dir).ok();
}
