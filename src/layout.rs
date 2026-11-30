//! Custom DVD menu layouts from the menu editor (JSON), as an alternative to ConvertX templates.
//!
//! A layout is a list of menus; every menu is either a **title menu** (VMGM, reached with the
//! remote's "Title" key; the first one is shown when the disc starts) or a **root menu** of one
//! title (that title's VTSM, reached with the "Menu" key during playback). Menus hold text, image
//! and video elements on a design canvas (normally the TV frame size). Any element can be a
//! button with an action: play a title, play a chapter, open another menu, play all.
//!
//! DVD constraints enforced by [`validate`]: rectangular hitboxes only (buttons cannot be
//! rotated), at most [`MAX_BUTTONS`] buttons per menu, no overlapping buttons, every PGC within
//! [`MAX_PGC_COMMANDS`] VM commands, all targets exist.
//!
//! Navigation across domains uses general registers:
//! - `g1` play-all flag (shared with the template path and the title-end dispatchers),
//! - `g2` dispatch code for a titleset's entry PGC: `1..=99` = chapter, `100 + j` = its j-th
//!   root menu; reset to 0 by every title and every visible root menu,
//! - `g3` code for the VMGM router (jumps a VTSM cannot do itself): `1000 + t` = play title t,
//!   `2000 + t` = enter titleset t's menus (with `g2` set by the caller),
//! - `g11` / `g12` disc-wide audio / subtitle choice of [`Action::SetGlobalAudio`] /
//!   [`Action::SetGlobalSubtitle`]: `g11` = 1-based track (0 = none); `g12` = the SPRM2 value
//!   `64 + stream` (shown), `1` = off, `0` = none (so it needs no "set" flag). Every title PGC applies
//!   them on entry when it has that track ([`author::GLOBAL_STREAMS`]); a title's own audio /
//!   subtitle button clears the matching register, so the last choice wins.
//!
//! Rendering ([`build_custom_menus`]): static elements are drawn with the template renderer's
//! text/image code into frame-sized transparent PNG layers; video elements stay separate layers
//! so ffmpeg composites them in z-order ([`crate::encoder::custom_menu_args`]); highlight and
//! select masks are 4-colour palette PNGs (0 transparent, 1 pattern, 2 emphasis 1 (anti-aliased
//! text edges), 3 emphasis 2 unused).

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};

use image::{imageops, imageops::FilterType, RgbaImage};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::author::{
    self, command_count, ButtonAction, ClipSource, MenuButton, MenuSpec, Navigation, Rect, TvStandard, MAX_BUTTONS,
    MAX_CHAPTERS, MAX_PGC_COMMANDS, MenuFrame,
};
use crate::encoder::{BackgroundOverlay, CustomMenuMedia, Fit, MenuBackground, MenuLayer};
use crate::menu::{self, IndexedImage, MenuPageFiles};
use crate::menu_anim;

pub const LAYOUT_VERSION: u32 = 1;
/// Loop length of a moving custom menu when the layout does not say.
pub const DEFAULT_MENU_SECS: f64 = 20.0;
/// Command resetting the titleset dispatch register (title PGCs and visible root menus).
pub const RESET_DISPATCH: &str = "g2 = 0;";
/// Disc-wide audio / subtitle choice registers (see the module header).
pub const GLOBAL_AUDIO: &str = "g11";
pub const GLOBAL_SUBTITLE: &str = "g12";

// ---------------------------------------------------------------------------
// Model (JSON written by the menu editor)
// ---------------------------------------------------------------------------

fn version_1() -> u32 {
    LAYOUT_VERSION
}
fn one() -> f32 {
    1.0
}
fn yes() -> bool {
    true
}

fn default_fastplay_timeout() -> u8 {
    10
}
fn default_title_1() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomLayout {
    #[serde(default = "version_1")]
    pub version: u32,
    /// Coordinate space of all elements (the editor's stage).
    #[serde(default)]
    pub canvas: Canvas,
    #[serde(default)]
    pub highlight: Highlight,
    /// Play the menus' intro animations (layouts of the menu editor: Blu-ray only; `false` = the finished pages straight away).
    #[serde(default = "yes")]
    pub animations: bool,
    /// Optional FastPlay configuration (VMGM Menu 1 interactive countdown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_play: Option<FastPlayConfig>,
    /// Editor draft metadata (`landing` / `classic`); ignored by the build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    /// Editor draft metadata (`global` / `perTitle` / `none`); ignored by the build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_mode: Option<String>,
    /// Editor draft metadata: `Some(false)` = drafted without a title screen; ignored by the build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_screen: Option<bool>,
    /// Editor draft metadata: `Some(false)` = drafted without chapter menus; ignored by the build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chapter_menus: Option<bool>,
    /// DVD menu display aspect, `4:3` (default) or `16:9` (anamorphic: the canvas keeps the 720
    /// frame pixels, each drawn 4/3 wider). Blu-ray menus are always 16:9 and ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aspect: Option<String>,
    pub menus: Vec<CustomMenu>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FastPlayConfig {
    pub enabled: bool,
    /// Countdown duration in seconds before automatic playback starts (default: 10s).
    #[serde(default = "default_fastplay_timeout")]
    pub timeout_secs: u8,
    /// Target title to play on timeout (defaults to Title 1).
    #[serde(default = "default_title_1")]
    pub target_title: u32,
    /// Destination when remote 'MENU' or on-screen 'Main Menu' is triggered.
    #[serde(default)]
    pub menu_target: FastPlayMenuTarget,
    /// Optional splash/announcement background (still image or short video).
    #[serde(default)]
    pub splash: Option<Background>,
    /// Optional voiceover audio ("FastPlay will begin in a moment...").
    #[serde(default)]
    pub audio: MenuSound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum FastPlayMenuTarget {
    /// Jump directly to Title 1's Root Menu in VTSM (`jump titleset 1 menu`).
    #[default]
    VtsmRoot,
    /// Jump to the Main Title Menu in VMGM (`jump menu 1` / `jump menu 2`).
    VmgmMain,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Canvas {
    pub width: u32,
    pub height: u32,
}

impl Default for Canvas {
    fn default() -> Self {
        Canvas { width: 720, height: 576 }
    }
}

/// Button colours (subpicture palette).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Highlight {
    /// Selected button (`#RRGGBB`).
    pub color: String,
    /// Activated button.
    pub select_color: String,
    /// 0..1
    pub opacity: f32,
}

impl Default for Highlight {
    fn default() -> Self {
        Highlight { color: "#FFD200".into(), select_color: "#FF6A00".into(), opacity: 0.8 }
    }
}

/// Own colours of one button (instead of the layout's [`Highlight`]). A menu can show at most
/// [`MAX_COLOR_PAIRS`] different pairs: every pair needs its own pixel value of the 4-colour
/// subpicture (one value is transparent).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ButtonColors {
    pub color: String,
    pub select_color: String,
}

/// Different button colour pairs one menu can use.
pub const MAX_COLOR_PAIRS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MenuRole {
    /// VMGM menu ("Title" key, disc start).
    Title,
    /// Root menu of one title (its VTSM, "Menu" key).
    Root,
    /// Audio/subtitle selection of one title (its VTSM, after its root menus).
    Settings,
}

/// End behaviour of a menu clip.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MenuPlayMode {
    /// Loop forever (moving menus) / hold forever (stills).
    #[default]
    Loop,
    /// Play once, then hold the last frame.
    Once,
    /// Play once, hold `timeout_secs`, then run the start button's action.
    OnceActivate,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomMenu {
    /// Unique id, referenced by `menu` actions.
    pub id: String,
    pub name: String,
    pub role: MenuRole,
    /// Root and settings menus: the 1-based title they belong to.
    #[serde(default)]
    pub title: Option<u32>,
    #[serde(default)]
    pub background: Background,
    /// Loop length of a moving menu (videos, video background or sound).
    #[serde(default)]
    pub duration_secs: Option<f64>,
    #[serde(default)]
    pub audio: MenuSound,
    /// Blu-ray: length of the intro the elements' [`Element::intro`] keys run in (the keys of a
    /// template page). `None` = no intro.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intro_secs: Option<f64>,
    /// What happens when the menu clip ends; `None` = loop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play_mode: Option<MenuPlayMode>,
    /// [`MenuPlayMode::OnceActivate`]: seconds the last frame holds before the start button runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<f64>,
    /// Editor-only sidebar group; ignored by the build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Bottom to top.
    #[serde(default)]
    pub elements: Vec<Element>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Background {
    /// `#RRGGBB`, used when there is neither image nor video.
    pub color: String,
    pub image: Option<String>,
    pub video: Option<VideoRef>,
    /// Gaussian blur sigma in pixels (0 = sharp, max. 50).
    pub blur: f32,
    /// Shading over the background so texts stay legible.
    #[serde(rename = "gradientOverlay")]
    pub overlay: BackgroundOverlay,
}

impl Default for Background {
    fn default() -> Self {
        Background { color: "#000000".into(), image: None, video: None, blur: 0.0, overlay: BackgroundOverlay::None }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoRef {
    /// 1-based title (unused when `path` is set).
    #[serde(default)]
    pub title: u32,
    /// Start in the title (default: 10 % of its runtime) or in the file (default: 0).
    #[serde(default)]
    pub start_secs: Option<f64>,
    /// External video file instead of a title. An optional field rather than a tagged enum keeps
    /// every saved layout (`{title, startSecs}`) loading unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum MenuSound {
    #[default]
    None,
    Title { title: u32, #[serde(default)] start_secs: Option<f64> },
    File { path: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Element {
    #[serde(default)]
    pub id: String,
    #[serde(flatten)]
    pub content: Content,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    /// Clockwise in degrees; `Video` elements only support 90° steps (0 on video buttons).
    #[serde(default)]
    pub rotation: f64,
    #[serde(default = "one")]
    pub opacity: f32,
    #[serde(default)]
    pub action: Option<Action>,
    /// Button colours of this element; `None` = the layout's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlight: Option<ButtonColors>,
    /// Editor-only grouping (elements sharing an id move together); ignored by the build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Intro keyframes by time (empty = the element is just there). Before the first key the first
    /// value holds, after the last one the last key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub intro: Vec<ElementKey>,
    /// Hidden Easter Egg: Button hitbox and navigation active, but subpicture highlight is 100% transparent.
    #[serde(default)]
    pub easter_egg: bool,
    /// Explicit D-pad targets (element ids of buttons on the same menu); unset directions keep
    /// the automatic routing. Ignored on non-button elements.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nav: Option<NavOverride>,
    /// The action runs as soon as the button gets the focus (DVD `autoaction`, BD
    /// `auto_action_flag`). Ignored on non-button elements.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_execute: bool,
    /// Selection indicator: id of a button on the same menu. The element is not drawn into the
    /// background; its shape only joins that button's highlight/select overlays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indicator_for: Option<String>,
}

/// Per-direction D-pad overrides of a button; `None` = automatic.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub down: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right: Option<String>,
}

impl NavOverride {
    fn dirs(&self) -> [(&'static str, &Option<String>); 4] {
        [("up", &self.up), ("down", &self.down), ("left", &self.left), ("right", &self.right)]
    }
}

/// Applies the menu's [`Element::nav`] overrides on top of the automatic navigation of
/// `buttons` (built from `menu`'s elements, `template_index` = element index). Targets that are
/// not a button on this page, or the button itself, are ignored ([`validate`] rejects them).
pub(crate) fn apply_nav_overrides(menu: &CustomMenu, buttons: &mut [MenuButton]) {
    let name_of = |id: &str| -> Option<String> {
        let idx = menu.elements.iter().position(|e| e.id == id && e.action.is_some())?;
        buttons.iter().find(|b| b.template_index == idx).map(|b| b.name.clone())
    };
    let targets: Vec<[Option<String>; 4]> = buttons
        .iter()
        .map(|b| {
            let Some(o) = menu.elements.get(b.template_index).and_then(|e| e.nav.as_ref()) else { return Default::default() };
            o.dirs().map(|(_, id)| id.as_deref().and_then(name_of).filter(|n| *n != b.name))
        })
        .collect();
    for (b, [up, down, left, right]) in buttons.iter_mut().zip(targets) {
        for (slot, t) in [(&mut b.nav.up, up), (&mut b.nav.down, down), (&mut b.nav.left, left), (&mut b.nav.right, right)] {
            if t.is_some() {
                *slot = t;
            }
        }
    }
}

/// Box and opacity of an element `t` seconds into the intro (canvas coordinates; the box may lie
/// partly or wholly outside the canvas or have no size).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ElementKey {
    pub t: f64,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub opacity: f32,
}

fn default_font() -> String {
    "Arial".into()
}
fn default_size() -> f32 {
    32.0
}
fn white() -> String {
    "#FFFFFF".into()
}
fn center() -> String {
    "center".into()
}
fn cover() -> Fit {
    Fit::Cover
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Content {
    Text {
        text: String,
        #[serde(default = "default_font")]
        font: String,
        #[serde(default = "default_size")]
        size: f32,
        #[serde(default = "white")]
        color: String,
        /// `left`, `center`, `right`.
        #[serde(default = "center")]
        align: String,
        #[serde(default)]
        bold: bool,
        #[serde(default)]
        italic: bool,
        #[serde(default)]
        shadow: bool,
        /// Break lines at the box width (otherwise only at `\n`; overlong lines end with "…").
        #[serde(default)]
        wrap: bool,
        /// Fill colour of the element box behind the text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bg_color: Option<String>,
        /// Opacity of the box fill (default 1).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bg_opacity: Option<f32>,
        /// Horizontal corner radius of the box fill, canvas units (clamped to half the box).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rx: Option<f32>,
        /// Vertical corner radius of the box fill.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ry: Option<f32>,
        /// Text area = box inset by this on all sides.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        padding: Option<f32>,
        /// Shadow colour (default black; only with `shadow`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shadow_color: Option<String>,
        /// Shadow opacity (default 0.67).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shadow_opacity: Option<f32>,
        /// Shadow offset (default 2).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shadow_x: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shadow_y: Option<f32>,
        /// Shadow blur radius (default 0).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shadow_blur: Option<f32>,
        /// Glyph outline colour.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outline_color: Option<String>,
        /// Glyph outline width, canvas units (0 = none).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outline_width: Option<f32>,
    },
    Image {
        src: String,
        #[serde(default)]
        fit: Fit,
        /// Normalized part of the picture to show, applied before `fit`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        crop: Option<CropRect>,
    },
    /// Built-in symbol (see [`crate::icons`]) in `color`; as a button its shape is the highlight.
    Icon {
        icon: String,
        #[serde(default = "white")]
        color: String,
    },
    /// Moving clip of a title, or of an external file when `path` is set (then `title` is unused).
    Video {
        #[serde(default)]
        title: u32,
        #[serde(default)]
        start_secs: Option<f64>,
        #[serde(default = "cover")]
        fit: Fit,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<PathBuf>,
    },
    /// Filled rectangle with an optional border (canvas units); a button when it has an action.
    Rect {
        #[serde(default = "white")]
        color: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        border_color: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        border_width: Option<f32>,
    },
}

/// Normalized crop of a picture (0..1 of its natural size).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CropRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Pixels of a `Rect` element (shared by the DVD and Blu-ray renderers): `fill`, with the
/// outer `border.1` pixels painted in `border.0`; `alpha` is the fill opacity.
pub(crate) fn rect_image(fill: [u8; 3], border: Option<([u8; 3], u32)>, w: u32, h: u32, alpha: u8) -> RgbaImage {
    let mut img = RgbaImage::from_pixel(w, h, image::Rgba([fill[0], fill[1], fill[2], alpha]));
    if let Some((c, bpx)) = border {
        for (x, y, p) in img.enumerate_pixels_mut() {
            if x < bpx || y < bpx || x >= w.saturating_sub(bpx) || y >= h.saturating_sub(bpx) {
                *p = image::Rgba([c[0], c[1], c[2], alpha]);
            }
        }
    }
    img
}

/// Border of a `Rect` in frame pixels: scaled like font sizes, at least 1 px, at most half the smaller side.
pub(crate) fn rect_border(
    border_color: &Option<String>,
    border_width: &Option<f32>,
    canvas: Canvas,
    frame: impl Into<MenuFrame>,
    bw: u32,
    bh: u32,
) -> Option<([u8; 3], u32)> {
    let width = border_width.filter(|w| *w > 0.0)?;
    let c = parse_color(border_color.as_deref()?)?;
    let bpx = (frame_font_size(width, canvas, frame).round() as u32).max(1).min(bw.min(bh) / 2);
    Some((c, bpx))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Action {
    PlayTitle { title: u32 },
    PlayChapter { title: u32, chapter: u32 },
    Menu {
        menu: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transition: Option<TransitionVideo>,
    },
    PlayAll,
    /// Select the audio track with this source stream index (ffprobe index of the input) – the
    /// build maps it to the DVD audio stream number. Root/settings menus only.
    SetAudio { source: u32 },
    /// Select the subtitle with this source stream index (`null` = subtitles off).
    SetSubtitle { source: Option<u32> },
    /// Custom conditional VM script (e.g. "if (g4 == 1) link button 2; else jump menu 3;")
    CustomVm { script: String },
    /// Disc-wide audio choice: the 1-based track position, applied to every title that has it.
    /// Any menu role.
    SetGlobalAudio { track: u32 },
    /// Disc-wide subtitle choice (`null` = off), applied to every title that has the track.
    SetGlobalSubtitle { track: Option<u32> },
}

impl Action {
    pub fn is_global_stream(&self) -> bool {
        matches!(self, Action::SetGlobalAudio { .. } | Action::SetGlobalSubtitle { .. })
    }
}

/// Whether any button of the layout makes a disc-wide audio / subtitle choice.
pub fn has_global_streams(layout: &CustomLayout) -> bool {
    layout.menus.iter().flat_map(|m| &m.elements).any(|e| e.action.as_ref().is_some_and(Action::is_global_stream))
}

impl Action {
    pub fn menu(id: impl Into<String>) -> Self {
        Action::Menu { menu: id.into(), transition: None }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransitionVideo {
    pub video: VideoAssetSource,
    pub duration_secs: f64,
    #[serde(default)]
    pub audio: MenuSound,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "camelCase")]
pub enum VideoAssetSource {
    Title { title: u32, start_secs: Option<f64> },
    File { path: PathBuf, in_point_secs: Option<f64> },
}

impl CustomLayout {
    pub fn from_json(json: &str) -> Result<Self, LayoutError> {
        serde_json::from_str(json).map_err(|e| LayoutError(vec![format!("Menu layout is not valid JSON: {e}")]))
    }

    pub fn load(path: &Path) -> Result<Self, LayoutError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| LayoutError(vec![format!("{}: {e}", path.display())]))?;
        Self::from_json(&text)
    }

    /// `DvdLayout::menu_aspect` of a disc with these menus: `16:9` or `4:3`.
    pub fn menu_aspect(&self) -> &'static str {
        if self.aspect.as_deref() == Some("16:9") { "16:9" } else { "4:3" }
    }
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

/// What the layout may refer to: the project's titles.
#[derive(Debug, Clone)]
pub struct LayoutTitle {
    pub label: String,
    /// Number of chapters of the title.
    pub chapters: usize,
    pub duration_secs: f64,
    /// Source file and default sample start (10 %).
    pub clip: ClipSource,
    /// Source files in play order with their (trimmed) duration; `start_secs` is the trimmed start
    /// of the file. Empty: positions are read from `clip.path` directly.
    pub parts: Vec<(ClipSource, f64)>,
    /// Source stream indices of the audio tracks on the disc, in DVD stream order.
    pub audio_sources: Vec<u32>,
    /// Source stream indices of the subtitles on the disc, in DVD stream order.
    pub subtitle_sources: Vec<u32>,
    /// Final menu button labels of `audio_sources` / `subtitle_sources` (same order).
    pub audio_labels: Vec<String>,
    pub subtitle_labels: Vec<String>,
}

/// All problems of a layout (German, for the UI).
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutError(pub Vec<String>);

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Menu layout: {}", self.0.join("; "))
    }
}

impl std::error::Error for LayoutError {}

/// `#RGB` / `#RRGGBB`.
pub fn parse_color(s: &str) -> Option<[u8; 3]> {
    let h = s.trim().strip_prefix('#')?;
    let v = |t: &str| u8::from_str_radix(t, 16).ok();
    match h.len() {
        6 => Some([v(&h[0..2])?, v(&h[2..4])?, v(&h[4..6])?]),
        3 => Some([v(&h[0..1])? * 17, v(&h[1..2])? * 17, v(&h[2..3])? * 17]),
        _ => None,
    }
}

/// Normalizes a finite rotation angle in degrees into `[0.0, 360.0)`.
pub(crate) fn normalize_angle(deg: f64) -> f64 {
    if !deg.is_finite() {
        return 0.0;
    }
    let r = deg.rem_euclid(360.0);
    if r >= 360.0 || r == 0.0 { 0.0 } else { r }
}

/// True when `deg` is finite and effectively `0.0` modulo 360°.
pub(crate) fn is_unrotated(deg: f64) -> bool {
    if !deg.is_finite() {
        return false;
    }
    let r = normalize_angle(deg);
    r < 1e-6 || (360.0 - r) < 1e-6
}

/// Exact 90-degree step (`0`, `90`, `180`, `270`) if `deg` is finite and within epsilon of one.
pub(crate) fn video_rotation_deg(deg: f64) -> Option<u32> {
    if !deg.is_finite() {
        return None;
    }
    let norm = normalize_angle(deg);
    let step = ((norm / 90.0).round() as u32 * 90) % 360;
    let diff = (norm - step as f64).abs().min((360.0 - norm).abs());
    (diff < 1e-6).then_some(step)
}

/// Half-extents `(half_w, half_h)` of an unrotated `w`×`h` box rotated clockwise around its center
/// by `angle_deg`, compensating for non-square `pixel_aspect` (`display_w / display_h` per pixel).
pub(crate) fn rotated_half_extents(w: f64, h: f64, angle_deg: f64, pixel_aspect: f64) -> (f64, f64) {
    if is_unrotated(angle_deg) {
        return (w / 2.0, h / 2.0);
    }
    let pa = pixel_aspect.max(1e-6);
    let (sin, cos) = normalize_angle(angle_deg).to_radians().sin_cos();
    let (hw, hh) = (w / 2.0, h / 2.0);
    let new_hw = (hw * cos).abs() + ((hh / pa) * sin).abs();
    let new_hh = (hw * pa * sin).abs() + (hh * cos).abs();
    (new_hw, new_hh)
}

/// Axis-aligned bounding box `(x, y, w, h)` of `(x, y, w, h)` rotated clockwise around its center
/// by `angle_deg`, compensating for `pixel_aspect`.
pub(crate) fn rotated_aabb(x: f64, y: f64, w: f64, h: f64, angle_deg: f64, pixel_aspect: f64) -> (f64, f64, f64, f64) {
    if is_unrotated(angle_deg) {
        return (x, y, w, h);
    }
    let (new_hw, new_hh) = rotated_half_extents(w, h, angle_deg, pixel_aspect);
    let cx = x + w / 2.0;
    let cy = y + h / 2.0;
    (cx - new_hw, cy - new_hh, 2.0 * new_hw, 2.0 * new_hh)
}

/// Pixel aspect ratio in `canvas` units when displayed on `frame`.
pub(crate) fn canvas_pixel_aspect(canvas: Canvas, frame: MenuFrame) -> f64 {
    let sx = frame.width as f64 / canvas.width.max(1) as f64;
    let sy = frame.height as f64 / canvas.height.max(1) as f64;
    frame.pixel_aspect * sx / sy.max(1e-9)
}

/// Button rectangle of `e` on the TV frame (even y, clipped).
pub(crate) fn button_rect(e: &Element, canvas: Canvas, frame: impl Into<MenuFrame>) -> Option<Rect> {
    let frame = frame.into();
    let (w, h) = (frame.width, frame.height);
    if matches!(e.content, Content::Video { .. }) || is_unrotated(e.rotation) {
        return Rect::from_template(crate::author::TemplateRect {
            x: e.x.round() as i32,
            y: e.y.round() as i32,
            w: e.w.round().max(1.0) as u32,
            h: e.h.round().max(1.0) as u32,
            page_w: canvas.width,
            page_h: canvas.height,
            out_w: w,
            out_h: h,
        });
    }
    let sx = w as f64 / canvas.width.max(1) as f64;
    let sy = h as f64 / canvas.height.max(1) as f64;
    let (ax, ay, aw, ah) = rotated_aabb(e.x * sx, e.y * sy, e.w * sx, e.h * sy, e.rotation, frame.pixel_aspect);
    let clamp = |v: f64, max: u32| v.round().clamp(0.0, max as f64) as u32;
    let x0 = clamp(ax, w);
    let x1 = clamp(ax + aw, w);
    let y0 = clamp(ay, h) & !1;
    let y1 = (clamp(ay + ah, h) + 1).min(h) & !1;
    (x1 > x0 && y1 > y0).then_some(Rect { x0, y0, x1, y1 })
}

/// Button rectangle on a Blu-ray frame: the element's box, rounded and clipped (no field rule).
pub(crate) fn bd_button_rect(e: &Element, canvas: Canvas, frame: MenuFrame) -> Option<Rect> {
    let clamp = |v: i64, max: u32| v.clamp(0, max as i64) as u32;
    if matches!(e.content, Content::Video { .. }) || is_unrotated(e.rotation) {
        let (x, y, w, h) = frame_box(e, canvas, frame);
        let (x0, y0) = (clamp(x, frame.width), clamp(y, frame.height));
        let (x1, y1) = (clamp(x + w as i64, frame.width), clamp(y + h as i64, frame.height));
        return (x1 > x0 && y1 > y0).then_some(Rect { x0, y0, x1, y1 });
    }
    let sx = frame.width as f64 / canvas.width.max(1) as f64;
    let sy = frame.height as f64 / canvas.height.max(1) as f64;
    let (ax, ay, aw, ah) = rotated_aabb(e.x * sx, e.y * sy, e.w * sx, e.h * sy, e.rotation, frame.pixel_aspect);
    let clamp_f = |v: f64, max: u32| v.round().clamp(0.0, max as f64) as u32;
    let (x0, y0) = (clamp_f(ax, frame.width), clamp_f(ay, frame.height));
    let (x1, y1) = (clamp_f(ax + aw, frame.width), clamp_f(ay + ah, frame.height));
    (x1 > x0 && y1 > y0).then_some(Rect { x0, y0, x1, y1 })
}

pub(crate) fn overlaps(a: Rect, b: Rect) -> bool {
    a.x0 < b.x1 && b.x0 < a.x1 && a.y0 < b.y1 && b.y0 < a.y1
}

pub(crate) fn rect_union(a: Rect, b: Rect) -> Rect {
    Rect { x0: a.x0.min(b.x0), y0: a.y0.min(b.y0), x1: a.x1.max(b.x1), y1: a.y1.max(b.y1) }
}

pub(crate) fn element_name(e: &Element, n: usize) -> String {
    let kind = match &e.content {
        Content::Text { text, .. } => format!("Text '{}'", text.lines().next().unwrap_or("").chars().take(24).collect::<String>()),
        Content::Image { .. } => "Image".into(),
        Content::Icon { icon, .. } => format!("Icon '{icon}'"),
        Content::Video { .. } => "Video".into(),
        Content::Rect { .. } => "Rectangle".into(),
    };
    format!("Element {} ({kind})", n + 1)
}

/// (marked, activated) colours of a button.
pub(crate) fn button_colors(layout: &CustomLayout, e: &Element) -> ([u8; 3], [u8; 3]) {
    let (hl, sel) = match &e.highlight {
        Some(c) => (&c.color, &c.select_color),
        None => (&layout.highlight.color, &layout.highlight.select_color),
    };
    (parse_color(hl).unwrap_or([255, 210, 0]), parse_color(sel).unwrap_or([255, 106, 0]))
}

/// The different colour pairs of a menu's buttons, in order of first use.
fn color_pairs(layout: &CustomLayout, menu: &CustomMenu) -> Vec<([u8; 3], [u8; 3])> {
    let mut pairs = Vec::new();
    for e in menu.elements.iter().filter(|e| e.action.is_some()) {
        let p = button_colors(layout, e);
        if !pairs.contains(&p) {
            pairs.push(p);
        }
    }
    pairs
}

/// The lines a text element shows on `tv` (see [`menu::text_lines`]); `None` for other
/// elements. The menu editor displays exactly these.
pub fn element_text_lines(e: &Element, canvas: Canvas, tv: impl Into<MenuFrame> + Copy) -> Option<Vec<String>> {
    let Content::Text { text, font, size, bold, italic, wrap, .. } = &e.content else { return None };
    let (_, _, w, h) = frame_box(e, canvas, tv);
    let w = (w as f64 * text_squeeze(tv.into())).round() as u32;
    Some(menu::text_lines(
        text,
        &menu::TextLinesParams {
            family: font,
            size_px: frame_font_size(*size, canvas, tv),
            bold: *bold,
            italic: *italic,
            wrap: *wrap,
            width: w,
            height: h,
        },
    ))
}

/// Computes remote-control directional navigation links (`(element_id, Navigation)`) for all
/// button elements in `menu` using the exact same button rectangle clipping and
/// [`author::compute_navigation`] algorithm as DVD / Blu-ray menu authoring.
pub fn menu_button_navigation(
    menu: &CustomMenu,
    canvas: Canvas,
    frame: impl Into<MenuFrame>,
    bluray: bool,
) -> Vec<(String, Navigation)> {
    let frame = frame.into();
    let mut buttons: Vec<MenuButton> = menu
        .elements
        .iter()
        .enumerate()
        .filter(|(_, e)| e.action.is_some())
        .filter_map(|(n, e)| {
            let rect = if bluray {
                bd_button_rect(e, canvas, frame)
            } else {
                button_rect(e, canvas, frame)
            }?;
            Some(MenuButton {
                name: e.id.clone(),
                template_index: n,
                location: "CUSTOM".into(),
                rect,
                action: ButtonAction::Commands(String::new()),
                label: None,
                thumbnail: None,
                clip: None,
                nav: Navigation::default(),
                auto_action: false,
            })
        })
        .collect();
    author::compute_navigation(&mut buttons);
    apply_nav_overrides(menu, &mut buttons);
    buttons.into_iter().map(|b| (b.name, b.nav)).collect()
}

/// `pre` of a DVD menu page with auto-action buttons: the focus starts on the first other button
/// (`s8` = SPRM8), never on a remembered auto-action button that would fire on entry and could loop.
fn focus_pre(base: Option<&str>, buttons: &[MenuButton]) -> Option<String> {
    let first = buttons.iter().position(|b| !b.auto_action).filter(|_| buttons.iter().any(|b| b.auto_action));
    match (base, first) {
        (base, None) => base.map(str::to_string),
        (None, Some(i)) => Some(format!("s8 = {}k;", i + 1)),
        (Some(base), Some(i)) => Some(format!("{base} s8 = {}k;", i + 1)),
    }
}

/// Gives every menu without its own sound the global default menu audio file. FastPlay and
/// transition sounds are left alone.
pub fn apply_default_menu_audio(layout: &mut CustomLayout, path: &std::path::Path) {
    for m in &mut layout.menus {
        if m.audio == MenuSound::None {
            m.audio = MenuSound::File { path: path.to_string_lossy().into_owned() };
        }
    }
}

/// Checks the layout against the DVD limits and the project's titles. Navigation command
/// counts are checked by [`plan_navigation`] (also called here).
pub fn validate(layout: &CustomLayout, titles: &[LayoutTitle], tv: TvStandard) -> Result<(), LayoutError> {
    validate_impl(layout, titles, tv.menu_frame(layout.menu_aspect()), false)
}

/// Blu-ray rules: 16:9 canvas, axis-aligned non-overlapping buttons, at most [`MAX_BD_BUTTONS`]
/// per menu; no colour-pair or VM command limits (the navigation is planned by `bd_menu`).
pub fn validate_bd(layout: &CustomLayout, titles: &[LayoutTitle], frame: MenuFrame) -> Result<(), LayoutError> {
    validate_impl(layout, titles, frame, true)
}

/// Buttons per Blu-ray menu (IG button ids are 16 bit; the ICS button count is limited to 255).
pub const MAX_BD_BUTTONS: usize = 255;

fn validate_impl(layout: &CustomLayout, titles: &[LayoutTitle], frame: MenuFrame, bd: bool) -> Result<(), LayoutError> {
    let medium = if bd { "Blu-ray" } else { "DVD" };
    let mut errs = Vec::new();
    let c = layout.canvas;
    if c.width < 16 || c.height < 16 {
        errs.push("Canvas is too small".to_string());
    }
    if bd && (c.width as u64 * 9 != c.height as u64 * 16) {
        errs.push(format!("Canvas {}×{} is not 16:9 (Blu-ray menus are 16:9)", c.width, c.height));
    }
    if layout.menus.is_empty() {
        errs.push("no menus".to_string());
    }
    if !layout.menus.iter().any(|m| m.role == MenuRole::Title) {
        errs.push("at least one title menu is required (it appears when the disc is inserted)".to_string());
    }
    for (name, col) in [("Markierungsfarbe", &layout.highlight.color), ("Auswahlfarbe", &layout.highlight.select_color)] {
        if parse_color(col).is_none() {
            errs.push(format!("{name} '{col}' is not a colour (#RRGGBB)"));
        }
    }
    let mut ids = BTreeSet::new();
    for m in &layout.menus {
        if m.id.trim().is_empty() || !ids.insert(m.id.as_str()) {
            errs.push(format!("Menu '{}': id '{}' is missing or duplicated", m.name, m.id));
        }
    }
    let title_ok = |t: u32| t >= 1 && (t as usize) <= titles.len();
    for m in &layout.menus {
        let menu = |msg: String| format!("Menu '{}': {msg}", m.name);
        match (m.role, m.title) {
            (MenuRole::Root | MenuRole::Settings, Some(t)) if title_ok(t) => {}
            (MenuRole::Root, t) => errs.push(menu(format!("A root menu needs a valid title (is {t:?})"))),
            (MenuRole::Settings, t) => errs.push(menu(format!("A settings menu needs a valid title (is {t:?})"))),
            (MenuRole::Title, _) => {}
        }
        if parse_color(&m.background.color).is_none() {
            errs.push(menu(format!("Background colour '{}' is not a colour", m.background.color)));
        }
        if !(0.0..=50.0).contains(&m.background.blur) {
            errs.push(menu("Blur must be between 0 and 50".into()));
        }
        if let Some(img) = &m.background.image {
            if !Path::new(img).is_file() {
                errs.push(menu(format!("Background image not found: {img}")));
            }
        }
        if let Some(v) = &m.background.video {
            match &v.path {
                Some(p) if !p.is_file() => errs.push(menu(format!("Background video not found: {}", p.display()))),
                None if !title_ok(v.title) => errs.push(menu(format!("Background video: title {} does not exist", v.title))),
                _ => {}
            }
        }
        match &m.audio {
            MenuSound::Title { title, .. } if !title_ok(*title) => errs.push(menu(format!("Audio: title {title} does not exist"))),
            MenuSound::File { path } if !Path::new(path).is_file() => errs.push(menu(format!("Audio file not found: {path}"))),
            _ => {}
        }
        if m.timeout_secs.is_some_and(|t| !(0.0..=254.0).contains(&t)) {
            errs.push(menu("Timeout must be between 0 and 254 seconds".into()));
        }
        if m.play_mode == Some(MenuPlayMode::OnceActivate) && !m.elements.iter().any(|e| e.action.is_some() && !e.auto_execute) {
            errs.push(menu("'Play once, then activate' needs a start button (a button without auto-execute)".into()));
        }
        if let Some(d) = m.duration_secs {
            if !(1.0..=600.0).contains(&d) {
                errs.push(menu("Duration must be between 1 and 600 seconds".into()));
            }
        }
        let mut rects: Vec<(String, Rect)> = Vec::new();
        let rect_of = |e: &Element| if bd { bd_button_rect(e, c, frame) } else { button_rect(e, c, frame) };
        let canvas_pa = canvas_pixel_aspect(c, frame);
        for (n, e) in m.elements.iter().enumerate() {
            let el = |msg: &str| menu(format!("{}: {msg}", element_name(e, n)));
            let is_video = matches!(e.content, Content::Video { .. });
            if e.w < 1.0 || e.h < 1.0 {
                errs.push(el("Width and height must be at least 1"));
            }
            if !e.rotation.is_finite() {
                errs.push(el("Rotation must be a finite number"));
            } else if is_video && video_rotation_deg(e.rotation).is_none() {
                errs.push(el("Rotation only in 90° steps (0, 90, 180, 270)"));
            }
            let (ax, ay, aw, ah) = if is_video || !e.rotation.is_finite() {
                (e.x, e.y, e.w, e.h)
            } else {
                rotated_aabb(e.x, e.y, e.w, e.h, e.rotation, canvas_pa)
            };
            if ax < -0.5 || ay < -0.5 || ax + aw > c.width as f64 + 0.5 || ay + ah > c.height as f64 + 0.5 {
                errs.push(el("lies (partly) outside the canvas"));
            }
            if !(0.0..=1.0).contains(&e.opacity) {
                errs.push(el("Opacity must be between 0 and 1"));
            }
            match &e.content {
                Content::Text { color, size, bg_color, bg_opacity, rx, ry, padding, shadow_color, shadow_opacity, shadow_x, shadow_y, shadow_blur, outline_color, outline_width, .. } => {
                    if parse_color(color).is_none() {
                        errs.push(el(&format!("Text colour '{color}' is not a colour")));
                    }
                    if !(4.0..=300.0).contains(size) {
                        errs.push(el("Font size must be between 4 and 300"));
                    }
                    for (what, c) in [("Box", bg_color), ("Shadow", shadow_color), ("Outline", outline_color)] {
                        if c.as_deref().is_some_and(|c| parse_color(c).is_none()) {
                            errs.push(el(&format!("{what} colour '{}' is not a colour", c.as_deref().unwrap_or_default())));
                        }
                    }
                    for v in [bg_opacity, shadow_opacity].into_iter().flatten() {
                        if !(0.0..=1.0).contains(v) {
                            errs.push(el("Box/shadow opacity must be between 0 and 1"));
                        }
                    }
                    for v in [rx, ry, padding, shadow_blur, outline_width].into_iter().flatten() {
                        if !(0.0..=100.0).contains(v) {
                            errs.push(el("Radius, padding, blur and outline width must be between 0 and 100"));
                        }
                    }
                    for v in [shadow_x, shadow_y].into_iter().flatten() {
                        if !(-100.0..=100.0).contains(v) {
                            errs.push(el("Shadow offset must be between -100 and 100"));
                        }
                    }
                }
                Content::Image { src, .. } => {
                    if !Path::new(src).is_file() {
                        errs.push(el(&format!("Image not found: {src}")));
                    }
                }
                Content::Icon { icon, color } => {
                    if crate::icons::icon_svg(icon).is_none() {
                        errs.push(el(&format!("Unknown icon '{icon}'")));
                    }
                    if parse_color(color).is_none() {
                        errs.push(el(&format!("Icon colour '{color}' is not a colour")));
                    }
                }
                Content::Rect { color, border_color, border_width } => {
                    if parse_color(color).is_none() {
                        errs.push(el(&format!("Rectangle colour '{color}' is not a colour")));
                    }
                    if let Some(bc) = border_color.as_deref().filter(|bc| parse_color(bc).is_none()) {
                        errs.push(el(&format!("Border colour '{bc}' is not a colour")));
                    }
                    if border_width.is_some_and(|w| !(0.0..=100.0).contains(&w)) {
                        errs.push(el("Border width must be between 0 and 100"));
                    }
                }
                Content::Video { path: Some(p), .. } => {
                    if !p.is_file() {
                        errs.push(el(&format!("Video not found: {}", p.display())));
                    }
                }
                Content::Video { title, .. } => {
                    if !title_ok(*title) {
                        errs.push(el(&format!("Title {title} does not exist")));
                    }
                }
            }
            if let Some(colors) = &e.highlight {
                for (name, col) in [("Markierungsfarbe", &colors.color), ("Auswahlfarbe", &colors.select_color)] {
                    if parse_color(col).is_none() {
                        errs.push(el(&format!("{name} '{col}' is not a colour (#RRGGBB)")));
                    }
                }
            }
            if let Some(id) = &e.indicator_for {
                if e.action.is_some() {
                    errs.push(el("An indicator cannot have an action"));
                }
                if is_video {
                    errs.push(el("A video cannot be an indicator"));
                }
                match m.elements.iter().find(|x| &x.id == id) {
                    None => errs.push(el(&format!("Indicator points to an unknown element '{id}'"))),
                    Some(_) if *id == e.id => errs.push(el("Indicator points to itself")),
                    Some(t) if t.action.is_none() => errs.push(el(&format!("Indicator points to '{id}', which is not a button"))),
                    Some(_) => {}
                }
            }
            let Some(action) = &e.action else { continue };
            for (dir, id) in e.nav.iter().flat_map(|o| o.dirs()) {
                let Some(id) = id else { continue };
                match m.elements.iter().find(|x| &x.id == id) {
                    None => errs.push(el(&format!("D-pad {dir} points to an unknown element '{id}'"))),
                    Some(t) if t.action.is_none() => errs.push(el(&format!("D-pad {dir} points to '{id}', which is not a button"))),
                    Some(_) if *id == e.id => errs.push(el(&format!("D-pad {dir} points to the button itself"))),
                    Some(_) => {}
                }
            }
            if is_video && video_rotation_deg(e.rotation).unwrap_or(0) != 0 {
                errs.push(el(&format!("Video buttons cannot be rotated ({medium} video layers are axis-aligned rectangles)")));
            }
            match action {
                Action::PlayTitle { title } if !title_ok(*title) => errs.push(el(&format!("plays title {title}, which does not exist"))),
                Action::PlayChapter { title, chapter } => {
                    if !title_ok(*title) {
                        errs.push(el(&format!("plays title {title}, which does not exist")));
                    } else if *chapter < 1
                        || *chapter as usize > titles[*title as usize - 1].chapters
                        || *chapter as usize > MAX_CHAPTERS
                    {
                        errs.push(el(&format!(
                            "Chapter {chapter} of title {title} does not exist ({} chapters)",
                            titles[*title as usize - 1].chapters
                        )));
                    }
                }
                Action::Menu { menu: target, .. } if !layout.menus.iter().any(|x| &x.id == target) => {
                    errs.push(el(&format!("refers to an unknown menu '{target}'")))
                }
                Action::CustomVm { script } => {
                    if crate::dvdvm::parse(script).is_err() {
                        errs.push(el(&format!("invalid VM script: '{script}'")));
                    }
                }
                Action::SetAudio { .. } | Action::SetSubtitle { .. } => {
                    // Streams belong to a titleset: only its own root/settings menus can set them.
                    match m.title.filter(|&t| m.role != MenuRole::Title && title_ok(t)) {
                        None => errs.push(el("Audio/subtitle selection only works in the root and settings menus of a title")),
                        Some(t) => {
                            let lt = &titles[t as usize - 1];
                            match action {
                                Action::SetAudio { source } if !lt.audio_sources.contains(source) => errs.push(el(&format!(
                                    "Audio track (stream #{source}) is not selected for title {t}"
                                ))),
                                Action::SetSubtitle { source: Some(source) } if !lt.subtitle_sources.contains(source) => {
                                    errs.push(el(&format!("Subtitle (stream #{source}) is not selected for title {t}")))
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Action::SetGlobalAudio { track } | Action::SetGlobalSubtitle { track: Some(track) } => {
                    let audio = matches!(action, Action::SetGlobalAudio { .. });
                    let max = titles
                        .iter()
                        .map(|t| if audio { t.audio_sources.len() } else { t.subtitle_sources.len() })
                        .max()
                        .unwrap_or(0);
                    if *track < 1 || *track as usize > max {
                        let kind = if audio { "Audio track" } else { "Subtitle" };
                        errs.push(el(&format!("{kind} {track} does not exist (the titles have at most {max})")));
                    }
                }
                _ => {}
            }
            if let Some(r) = rect_of(e) {
                // On disc the button's rectangle also covers its indicators.
                let r = m
                    .elements
                    .iter()
                    .filter(|i| i.indicator_for.as_deref() == Some(e.id.as_str()) && i.action.is_none())
                    .filter_map(rect_of)
                    .fold(r, rect_union);
                for (other, o) in &rects {
                    if overlaps(r, *o) {
                        errs.push(el(&format!("overlaps {other} ({medium} buttons and their indicators must not overlap)")));
                    }
                }
                rects.push((element_name(e, n), r));
            }
        }
        let mut menu_buttons = m.elements.iter().filter(|e| e.action.is_some()).peekable();
        if menu_buttons.peek().is_some() && menu_buttons.all(|e| e.auto_execute) {
            errs.push(menu("every button runs on focus – the menu would act on entry; keep at least one button without auto-execute".into()));
        }
        let max_buttons = if bd {
            MAX_BD_BUTTONS
        } else if layout.menu_aspect() == "16:9" {
            author::MAX_WIDE_MENU_BUTTONS
        } else {
            MAX_BUTTONS
        };
        if rects.len() > max_buttons {
            errs.push(menu(format!("{} buttons, a {medium} menu page allows at most {max_buttons}", rects.len())));
        }
        let pairs = color_pairs(layout, m);
        if bd {
            // Real alpha in the IG palette: any number of colours, but one 256-entry palette.
        } else if pairs.len() > MAX_COLOR_PAIRS {
            errs.push(menu(format!(
                "{} different button colours – a DVD menu page can show at most {MAX_COLOR_PAIRS} colour pairs (highlighted/activated)",
                pairs.len()
            )));
        }
        // The pixel value of a pair is found from either colour, so colours cannot be shared.
        let shared = !bd && pairs.iter().enumerate().any(|(i, a)| pairs[i + 1..].iter().any(|b| a.0 == b.0 || a.1 == b.1));
        if shared {
            errs.push(menu(
                "Buttons with the same highlight colour also need the same activation colour (and vice versa)".into(),
            ));
        }
    }
    if errs.is_empty() && !bd {
        if let Err(e) = plan_navigation(layout, titles) {
            errs.extend(e.0);
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(LayoutError(errs))
    }
}

// ---------------------------------------------------------------------------
// Navigation
// ---------------------------------------------------------------------------

/// Where a menu lives on the disc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// VMGM menu PGC number.
    Vmgm(u32),
    /// Root menu of `title`: PGC number in its VTSM and the 1-based index among its root menus.
    Vtsm { title: u32, pgc: u32, index: u32 },
}

/// The navigation of a whole layout: where every menu goes and every command.
#[derive(Debug, Clone, PartialEq)]
pub struct NavigationPlan {
    /// Per menu (layout order).
    pub placement: Vec<Placement>,
    /// Per menu, per element: the button commands (`None` for plain elements).
    pub commands: Vec<Vec<Option<String>>>,
    /// Per title: the dispatcher PGC (VTSM menu 1) commands, if the titleset needs one.
    pub dispatchers: Vec<Option<String>>,
    /// VMGM router PGC number and commands, if any VTSM button leaves its titleset.
    pub router: Option<(u32, String)>,
    /// Per title: the VMGM menu its playback returns to.
    pub main_menu_pages: Vec<u32>,
    /// Number of visible VMGM menus.
    pub title_menus: u32,
    /// Base PGC number of the first visible title menu in the VMGM (1, or 2 when FastPlay occupies PGC 1).
    pub vmgm_base: u32,
    /// Bridge PGCs for menu-to-menu transition videos.
    pub bridges: Vec<BridgePgc>,
}

/// A Bridge PGC that plays a transition video before navigating to the target menu.
#[derive(Debug, Clone, PartialEq)]
pub struct BridgePgc {
    pub placement: Placement,
    pub post_cmd: String,
    pub transition: TransitionVideo,
    pub vob: String,
}

const ROUTER_PLAY: u32 = 1000;
const ROUTER_ENTER: u32 = 2000;
const DISPATCH_MENU: u32 = 100;

/// Computes placements, button commands, dispatchers and the router for `titles` titles,
/// with VMGM title menus starting at PGC 1.
pub fn plan_navigation(layout: &CustomLayout, title_info: &[LayoutTitle]) -> Result<NavigationPlan, LayoutError> {
    plan_navigation_with_offset(layout, title_info, 1)
}

/// Computes placements, button commands, dispatchers and the router for `titles` titles,
/// with VMGM title menus starting at `vmgm_base` (e.g. 2 when a First Play menu occupies PGC 1).
pub fn plan_navigation_with_offset(
    layout: &CustomLayout,
    title_info: &[LayoutTitle],
    vmgm_base: u32,
) -> Result<NavigationPlan, LayoutError> {
    let titles = title_info.len();
    // 1. Visible menus: title menus in the VMGM; root menus, then settings menus, in their
    //    title's VTSM (`roots` holds both, in that order).
    let title_menus: Vec<usize> = (0..layout.menus.len()).filter(|&i| layout.menus[i].role == MenuRole::Title).collect();
    let mut roots: Vec<Vec<usize>> = vec![Vec::new(); titles];
    for role in [MenuRole::Root, MenuRole::Settings] {
        for (i, m) in layout.menus.iter().enumerate() {
            if let (true, Some(t)) = (m.role == role, m.title) {
                if let Some(list) = roots.get_mut(t as usize - 1) {
                    list.push(i);
                }
            }
        }
    }
    let by_id: HashMap<&str, usize> = layout.menus.iter().enumerate().map(|(i, m)| (m.id.as_str(), i)).collect();
    let location = |i: usize| -> Option<u32> {
        // None = VMGM, Some(t) = VTSM of title t.
        match layout.menus[i].role {
            MenuRole::Title => None,
            MenuRole::Root | MenuRole::Settings => layout.menus[i].title,
        }
    };
    let root_index = |i: usize| -> u32 {
        let t = layout.menus[i].title.unwrap_or(1) as usize - 1;
        roots[t].iter().position(|&x| x == i).map_or(1, |p| p as u32 + 1)
    };

    // 2. Which titlesets need a dispatcher (entered from outside for a chapter or a non-first
    //    root menu), and whether VTSM buttons need the VMGM router.
    let mut codes: Vec<BTreeSet<u32>> = vec![BTreeSet::new(); titles];
    let mut router_codes: BTreeSet<u32> = BTreeSet::new();
    let actions = || {
        layout
            .menus
            .iter()
            .enumerate()
            .flat_map(|(mi, m)| m.elements.iter().filter_map(move |e| e.action.as_ref().map(|a| (mi, a))))
    };
    for (mi, action) in actions() {
        let from = location(mi);
        match action {
            Action::PlayChapter { title, chapter } if from != Some(*title) => {
                codes[*title as usize - 1].insert(*chapter);
                if from.is_some() {
                    router_codes.insert(ROUTER_ENTER + title);
                }
            }
            Action::PlayTitle { title } if from.is_some() && from != Some(*title) => {
                router_codes.insert(ROUTER_PLAY + title);
            }
            Action::PlayAll if from.is_some() => {
                router_codes.insert(ROUTER_PLAY + 1);
            }
            Action::Menu { menu, .. } => {
                let Some(&target) = by_id.get(menu.as_str()) else { continue };
                if let Some(t) = location(target) {
                    if from != Some(t) {
                        let j = root_index(target);
                        if j > 1 {
                            codes[t as usize - 1].insert(DISPATCH_MENU + j);
                        }
                        if from.is_some() {
                            router_codes.insert(ROUTER_ENTER + t);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // 3. Placement: VTSM menu numbers start after the dispatcher.
    let has_dispatcher: Vec<bool> = codes.iter().map(|c| !c.is_empty()).collect();
    let mut placement = vec![Placement::Vmgm(0); layout.menus.len()];
    for (n, &i) in title_menus.iter().enumerate() {
        placement[i] = Placement::Vmgm(vmgm_base + n as u32);
    }
    for (t, list) in roots.iter().enumerate() {
        for (j, &i) in list.iter().enumerate() {
            let pgc = j as u32 + 1 + has_dispatcher[t] as u32;
            placement[i] = Placement::Vtsm { title: t as u32 + 1, pgc, index: j as u32 + 1 };
        }
    }

    // 3b. Bridge PGCs for menu-to-menu transitions.
    let mut bridges = Vec::new();
    let mut next_vmgm_bridge = vmgm_base + title_menus.len() as u32;
    let mut next_vtsm_bridge: Vec<u32> = (0..titles)
        .map(|t| roots[t].len() as u32 + 1 + has_dispatcher[t] as u32)
        .collect();
    let mut bridge_button_cmds: HashMap<(usize, usize), String> = HashMap::new();

    for (mi, m) in layout.menus.iter().enumerate() {
        let from = location(mi);
        for (ei, e) in m.elements.iter().enumerate() {
            let Some(Action::Menu { menu, transition: Some(tr) }) = &e.action else { continue };
            let Some(&target) = by_id.get(menu.as_str()) else { continue };
            let to = location(target);

            let vob_name = match &tr.video {
                VideoAssetSource::File { path, .. } => {
                    let file_name = path.file_name().and_then(|f| f.to_str()).unwrap_or("");
                    if file_name.ends_with(".mpg") {
                        file_name.to_string()
                    } else {
                        format!("cm_trans_{:02}.mpg", bridges.len() + 1)
                    }
                }
                VideoAssetSource::Title { .. } => format!("cm_trans_{:02}.mpg", bridges.len() + 1),
            };

            let (bridge_placement, btn_cmd) = match from {
                None => {
                    let pgc = next_vmgm_bridge;
                    next_vmgm_bridge += 1;
                    (Placement::Vmgm(pgc), format!("jump menu {pgc};"))
                }
                Some(t) if to == Some(t) => {
                    let pgc = next_vtsm_bridge[t as usize - 1];
                    next_vtsm_bridge[t as usize - 1] += 1;
                    (Placement::Vtsm { title: t, pgc, index: 0 }, format!("jump menu {pgc};"))
                }
                Some(_) => {
                    let pgc = next_vmgm_bridge;
                    next_vmgm_bridge += 1;
                    (Placement::Vmgm(pgc), format!("jump vmgm menu {pgc};"))
                }
            };

            let post_cmd = match (bridge_placement, placement[target]) {
                (Placement::Vmgm(_), Placement::Vmgm(n)) => format!("jump menu {n};"),
                (Placement::Vmgm(_), Placement::Vtsm { title, index, .. }) => {
                    let g2 = if index > 1 { DISPATCH_MENU + index } else { 0 };
                    if g2 > 0 {
                        format!("g2 = {g2}; jump titleset {title} menu;")
                    } else {
                        format!("jump titleset {title} menu;")
                    }
                }
                (Placement::Vtsm { title: t_br, .. }, Placement::Vtsm { title: t_dest, pgc, .. }) if t_br == t_dest => {
                    format!("jump menu {pgc};")
                }
                _ => unreachable!("invalid bridge placement topology"),
            };

            bridge_button_cmds.insert((mi, ei), btn_cmd);
            bridges.push(BridgePgc {
                placement: bridge_placement,
                post_cmd,
                transition: tr.clone(),
                vob: vob_name,
            });
        }
    }
    let num_vmgm_bridges = bridges.iter().filter(|b| matches!(b.placement, Placement::Vmgm(_))).count() as u32;
    let router_no = (!router_codes.is_empty()).then_some(vmgm_base + title_menus.len() as u32 + num_vmgm_bridges);

    // 4. Where each title's playback returns to: the first title menu that plays it or opens
    // its root menu (a chapter title's thumbnail leads to its root menu instead of playing).
    let opens_root = |menu: &str, t: u32| layout.menus.iter().any(|m| m.id == menu && m.role == MenuRole::Root && m.title == Some(t));
    let main_menu_pages: Vec<u32> = (1..=titles as u32)
        .map(|t| {
            title_menus
                .iter()
                .enumerate()
                .find(|(_, &i)| {
                    layout.menus[i].elements.iter().any(|e| match &e.action {
                        Some(Action::PlayTitle { title }) | Some(Action::PlayChapter { title, .. }) => *title == t,
                        Some(Action::Menu { menu, .. }) => opens_root(menu, t),
                        _ => false,
                    })
                })
                .map_or(vmgm_base, |(n, _)| vmgm_base + n as u32)
        })
        .collect();

    // 5. Button commands.
    let enter_titleset = |t: u32, g2: u32, from: Option<u32>| -> String {
        match (from, router_no) {
            (None, _) => format!("g2 = {g2}; jump titleset {t} menu;"),
            (Some(_), Some(r)) => format!("g2 = {g2}; g3 = {}; jump vmgm menu {r};", ROUTER_ENTER + t),
            (Some(_), None) => unreachable!("router exists for cross-titleset jumps"),
        }
    };
    // A title's own choice cancels the disc-wide one (see the module header).
    let global = has_global_streams(layout);
    let clear = |reg: &str| if global { format!("{reg} = 0; ") } else { String::new() };
    let stay = |mi: usize| match placement[mi] {
        Placement::Vmgm(n) => n,
        Placement::Vtsm { pgc, .. } => pgc,
    };
    let mut commands = Vec::new();
    for (mi, m) in layout.menus.iter().enumerate() {
        let from = location(mi);
        let mut per = Vec::new();
        for (ei, e) in m.elements.iter().enumerate() {
            if let Some(cmd) = bridge_button_cmds.get(&(mi, ei)) {
                per.push(Some(cmd.clone()));
                continue;
            }
            let Some(action) = &e.action else {
                per.push(None);
                continue;
            };
            let cmd = match action {
                Action::PlayAll => match (from, router_no) {
                    (None, _) => "g1 = 1; jump title 1;".to_string(),
                    (Some(_), Some(r)) => format!("g1 = 1; g3 = {}; jump vmgm menu {r};", ROUTER_PLAY + 1),
                    (Some(_), None) => unreachable!(),
                },
                Action::PlayTitle { title } => match (from, router_no) {
                    (None, _) => format!("g1 = 0; jump title {title};"),
                    (Some(t), _) if t == *title => "g1 = 0; jump title 1;".to_string(),
                    (Some(_), Some(r)) => format!("g1 = 0; g3 = {}; jump vmgm menu {r};", ROUTER_PLAY + title),
                    (Some(_), None) => unreachable!(),
                },
                Action::PlayChapter { title, chapter } if from == Some(*title) => {
                    format!("g1 = 0; jump title 1 chapter {chapter};")
                }
                Action::PlayChapter { title, chapter } => format!("g1 = 0; {}", enter_titleset(*title, *chapter, from)),
                Action::SetAudio { source } | Action::SetSubtitle { source: Some(source) } => {
                    let Placement::Vtsm { title, pgc, .. } = placement[mi] else { unreachable!("validated: VTSM menus only") };
                    let lt = &title_info[title as usize - 1];
                    if matches!(action, Action::SetAudio { .. }) {
                        let n = lt.audio_sources.iter().position(|s| s == source).unwrap_or(0);
                        format!("{}audio = {n}; jump menu {pgc};", clear(GLOBAL_AUDIO))
                    } else {
                        // Bit 6 switches the subpicture display on.
                        let n = lt.subtitle_sources.iter().position(|s| s == source).unwrap_or(0);
                        format!("{}subtitle = {}; jump menu {pgc};", clear(GLOBAL_SUBTITLE), n + 64)
                    }
                }
                Action::SetSubtitle { source: None } => {
                    let Placement::Vtsm { pgc, .. } = placement[mi] else { unreachable!("validated: VTSM menus only") };
                    format!("{}subtitle = 0; jump menu {pgc};", clear(GLOBAL_SUBTITLE))
                }
                // Stored only; the title PGCs apply it on entry (author::GLOBAL_STREAMS).
                Action::SetGlobalAudio { track } => format!("{GLOBAL_AUDIO} = {track}; jump menu {};", stay(mi)),
                Action::SetGlobalSubtitle { track } => {
                    format!("{GLOBAL_SUBTITLE} = {}; jump menu {};", track.map_or(1, |k| 64 + k - 1), stay(mi))
                }
                Action::Menu { menu, .. } => {
                    let target = by_id[menu.as_str()];
                    match (placement[target], from) {
                        (Placement::Vmgm(n), None) => format!("jump menu {n};"),
                        (Placement::Vmgm(n), Some(_)) => format!("jump vmgm menu {n};"),
                        (Placement::Vtsm { title, pgc, .. }, Some(t)) if t == title => format!("jump menu {pgc};"),
                        (Placement::Vtsm { title, index, .. }, _) => {
                            let g2 = if index > 1 { DISPATCH_MENU + index } else { 0 };
                            enter_titleset(title, g2, from)
                        }
                    }
                }
                Action::CustomVm { script } => script.clone(),
            };
            per.push(Some(cmd));
        }
        commands.push(per);
    }

    // 6. Dispatchers and router.
    let dispatchers: Vec<Option<String>> = (0..titles)
        .map(|t| {
            if codes[t].is_empty() {
                return None;
            }
            let mut c = String::new();
            for &code in &codes[t] {
                if code < DISPATCH_MENU {
                    c.push_str(&format!("if (g2 eq {code}) jump title 1 chapter {code}; "));
                } else {
                    let index = code - DISPATCH_MENU;
                    let pgc = 1 + index; // after the dispatcher
                    c.push_str(&format!("if (g2 eq {code}) jump menu {pgc}; "));
                }
            }
            // Nothing (or the "Menu" key during playback): the first root menu, else back to
            // the title menu that plays this title.
            if roots[t].is_empty() {
                c.push_str(&format!("jump vmgm menu {};", main_menu_pages[t]));
            } else {
                c.push_str("jump menu 2;");
            }
            Some(c)
        })
        .collect();
    let router = router_no.map(|r| {
        let mut c = String::new();
        for &code in &router_codes {
            if code >= ROUTER_ENTER {
                c.push_str(&format!("if (g3 eq {code}) jump titleset {} menu; ", code - ROUTER_ENTER));
            } else {
                c.push_str(&format!("if (g3 eq {code}) jump title {}; ", code - ROUTER_PLAY));
            }
        }
        c.push_str(&format!("jump menu {vmgm_base};"));
        (r, c)
    });

    // 7. VM limits.
    let mut errs = Vec::new();
    for (t, d) in dispatchers.iter().enumerate() {
        if let Some(d) = d {
            if command_count(d) > MAX_PGC_COMMANDS {
                errs.push(format!(
                    "Title {}: {} jump targets from outside (chapters/menus) – more than {MAX_PGC_COMMANDS} DVD commands",
                    t + 1,
                    command_count(d)
                ));
            }
        }
    }
    if let Some((_, r)) = &router {
        if command_count(r) > MAX_PGC_COMMANDS {
            errs.push(format!("too many cross-title jumps from root menus ({} DVD commands, max. {MAX_PGC_COMMANDS})", command_count(r)));
        }
    }
    if !errs.is_empty() {
        return Err(LayoutError(errs));
    }
    Ok(NavigationPlan {
        placement,
        commands,
        dispatchers,
        router,
        main_menu_pages,
        title_menus: title_menus.len() as u32,
        vmgm_base,
        bridges,
    })
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Everything the build needs from a custom layout.
#[derive(Debug, Clone)]
pub struct CustomMenus {
    /// VMGM menu PGCs in order (visible title menus, then the router if any).
    pub vmgm_menus: Vec<MenuSpec>,
    /// Per title: its VTSM menu PGCs (dispatcher first if any, then its root menus).
    pub titleset_menus: Vec<Vec<MenuSpec>>,
    pub main_menu_pages: Vec<u32>,
    /// Visible pages to encode (spec + files), title menus first.
    pub pages: Vec<(MenuSpec, MenuPageFiles)>,
    /// `pre` commands for every title PGC.
    pub title_pre: String,
    pub warnings: Vec<String>,
}

/// The part of `img` selected by the normalized `crop`, clamped to the picture and at least 1 px.
pub(crate) fn crop_normalized(img: &RgbaImage, crop: &CropRect) -> RgbaImage {
    let (iw, ih) = img.dimensions();
    let unit = |v: f64| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
    let x0 = ((unit(crop.x) * iw as f64).round() as u32).min(iw.saturating_sub(1));
    let y0 = ((unit(crop.y) * ih as f64).round() as u32).min(ih.saturating_sub(1));
    let x1 = (((unit(crop.x) + unit(crop.w)).min(1.0) * iw as f64).round() as u32).clamp(x0 + 1, iw.max(1));
    let y1 = (((unit(crop.y) + unit(crop.h)).min(1.0) * ih as f64).round() as u32).clamp(y0 + 1, ih.max(1));
    imageops::crop_imm(img, x0, y0, x1 - x0, y1 - y0).to_image()
}

/// Alpha channel of `img` as glyph-like coverage (the highlight shape of an icon button).
pub(crate) fn icon_coverage(img: &RgbaImage) -> menu::Coverage {
    let mut cov = menu::Coverage::new(img.width(), img.height());
    for (i, p) in img.pixels().enumerate() {
        cov.data[i] = p[3] as f32 / 255.0;
    }
    cov
}

/// Fits `img` into `w`x`h` frame pixels; `Contain` leaves transparent bars. Contain/cover keep
/// the picture's proportions on the TV: the axis that ends up horizontal (the height when
/// `sideways`, i.e. rotated by 90°/270° afterwards) is first scaled by 1 / `pixel_aspect`.
pub(crate) fn fit_image(img: &RgbaImage, w: u32, h: u32, fit: Fit, pixel_aspect: f64, sideways: bool) -> RgbaImage {
    let squeezed;
    let img = if fit == Fit::Stretch || (pixel_aspect - 1.0).abs() < 1e-6 {
        img
    } else {
        let (iw, ih) = img.dimensions();
        let f = 1.0 / pixel_aspect;
        let (nw, nh) = if sideways { (iw, ((ih as f64 * f).round() as u32).max(1)) } else { (((iw as f64 * f).round() as u32).max(1), ih) };
        squeezed = imageops::resize(img, nw, nh, FilterType::Lanczos3);
        &squeezed
    };
    let (iw, ih) = img.dimensions();
    if iw == 0 || ih == 0 || w == 0 || h == 0 {
        return RgbaImage::new(w.max(1), h.max(1));
    }
    match fit {
        Fit::Stretch => imageops::resize(img, w, h, FilterType::Lanczos3),
        Fit::Contain => {
            let f = (w as f64 / iw as f64).min(h as f64 / ih as f64);
            let (nw, nh) = (((iw as f64 * f).round() as u32).clamp(1, w), ((ih as f64 * f).round() as u32).clamp(1, h));
            let scaled = imageops::resize(img, nw, nh, FilterType::Lanczos3);
            let mut out = RgbaImage::new(w, h);
            imageops::overlay(&mut out, &scaled, ((w - nw) / 2) as i64, ((h - nh) / 2) as i64);
            out
        }
        Fit::Cover => {
            let f = (w as f64 / iw as f64).max(h as f64 / ih as f64);
            let (nw, nh) = (((iw as f64 * f).ceil() as u32).max(w), ((ih as f64 * f).ceil() as u32).max(h));
            let scaled = imageops::resize(img, nw, nh, FilterType::Lanczos3);
            imageops::crop_imm(&scaled, (nw - w) / 2, (nh - h) / 2, w, h).to_image()
        }
    }
}

fn rotated_grid(
    src_w: u32,
    src_h: u32,
    angle_deg: f64,
    pixel_aspect: f64,
    origin: (i64, i64),
) -> (u32, u32, i64, i64, impl Fn(u32, u32) -> (f64, f64)) {
    let (new_hw, new_hh) = rotated_half_extents(src_w as f64, src_h as f64, angle_deg, pixel_aspect);
    let rw = (2.0 * new_hw).ceil().max(1.0) as u32 + 2;
    let rh = (2.0 * new_hh).ceil().max(1.0) as u32 + 2;
    let cx = origin.0 as f64 + src_w as f64 / 2.0;
    let cy = origin.1 as f64 + src_h as f64 / 2.0;
    let rx = (cx - rw as f64 / 2.0).round() as i64;
    let ry = (cy - rh as f64 / 2.0).round() as i64;
    let pa = pixel_aspect.max(1e-6);
    let (sin, cos) = normalize_angle(angle_deg).to_radians().sin_cos();
    let (src_cx, src_cy) = (src_w as f64 / 2.0, src_h as f64 / 2.0);
    let map = move |qx: u32, qy: u32| -> (f64, f64) {
        let dx_dst = (rx as f64 + qx as f64 + 0.5) - cx;
        let dy_dst = (ry as f64 + qy as f64 + 0.5) - cy;
        let dx_src = dx_dst * cos + (dy_dst / pa) * sin;
        let dy_src = -(dx_dst * pa) * sin + dy_dst * cos;
        (src_cx + dx_src - 0.5, src_cy + dy_src - 0.5)
    };
    (rw, rh, rx, ry, map)
}

fn sample_rgba_bilinear_premul(img: &RgbaImage, sx: f64, sy: f64) -> image::Rgba<u8> {
    let (w, h) = img.dimensions();
    if sx <= -1.0 || sy <= -1.0 || sx >= w as f64 || sy >= h as f64 {
        return image::Rgba([0, 0, 0, 0]);
    }
    let x0 = sx.floor() as i64;
    let y0 = sy.floor() as i64;
    let fx = (sx - x0 as f64) as f32;
    let fy = (sy - y0 as f64) as f32;
    let get = |px: i64, py: i64| -> [f32; 4] {
        if px < 0 || py < 0 || px >= w as i64 || py >= h as i64 {
            [0.0; 4]
        } else {
            let p = img.get_pixel(px as u32, py as u32).0;
            let a = p[3] as f32 / 255.0;
            [p[0] as f32 * a, p[1] as f32 * a, p[2] as f32 * a, a]
        }
    };
    let p00 = get(x0, y0);
    let p10 = get(x0 + 1, y0);
    let p01 = get(x0, y0 + 1);
    let p11 = get(x0 + 1, y0 + 1);
    let w00 = (1.0 - fx) * (1.0 - fy);
    let w10 = fx * (1.0 - fy);
    let w01 = (1.0 - fx) * fy;
    let w11 = fx * fy;
    let out_a = p00[3] * w00 + p10[3] * w10 + p01[3] * w01 + p11[3] * w11;
    if out_a <= 1e-5 {
        return image::Rgba([0, 0, 0, 0]);
    }
    let ch = |c: usize| -> u8 {
        ((p00[c] * w00 + p10[c] * w10 + p01[c] * w01 + p11[c] * w11) / out_a)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    image::Rgba([ch(0), ch(1), ch(2), (out_a * 255.0).round().clamp(0.0, 255.0) as u8])
}

fn sample_coverage_bilinear(cov: &menu::Coverage, sx: f64, sy: f64) -> f32 {
    if sx <= -1.0 || sy <= -1.0 || sx >= cov.width as f64 || sy >= cov.height as f64 {
        return 0.0;
    }
    let x0 = sx.floor() as i64;
    let y0 = sy.floor() as i64;
    let fx = (sx - x0 as f64) as f32;
    let fy = (sy - y0 as f64) as f32;
    let p00 = cov.at(x0, y0);
    let p10 = cov.at(x0 + 1, y0);
    let p01 = cov.at(x0, y0 + 1);
    let p11 = cov.at(x0 + 1, y0 + 1);
    (p00 * (1.0 - fx) * (1.0 - fy)
        + p10 * fx * (1.0 - fy)
        + p01 * (1.0 - fx) * fy
        + p11 * fx * fy)
        .clamp(0.0, 1.0)
}

/// Rotates `img` clockwise around its center by `angle_deg`, compensating for `pixel_aspect`.
/// Returns `(rotated_image, frame_x, frame_y)`; at `0°` returns the input unchanged at `origin`.
pub(crate) fn rotate_rgba(
    img: RgbaImage,
    angle_deg: f64,
    pixel_aspect: f64,
    origin: (i64, i64),
) -> (RgbaImage, i64, i64) {
    if is_unrotated(angle_deg) {
        return (img, origin.0, origin.1);
    }
    let (w, h) = img.dimensions();
    let (rw, rh, rx, ry, map) = rotated_grid(w, h, angle_deg, pixel_aspect, origin);
    let mut out = RgbaImage::new(rw, rh);
    for qy in 0..rh {
        for qx in 0..rw {
            let (sx, sy) = map(qx, qy);
            let px = sample_rgba_bilinear_premul(&img, sx, sy);
            if px.0[3] > 0 {
                out.put_pixel(qx, qy, px);
            }
        }
    }
    (out, rx, ry)
}

/// Rotates glyph/mask `cov` clockwise around its center by `angle_deg`, compensating for `pixel_aspect`.
/// Returns `(rotated_coverage, frame_x, frame_y)`; at `0°` returns the input unchanged at `origin`.
pub(crate) fn rotate_coverage(
    cov: menu::Coverage,
    angle_deg: f64,
    pixel_aspect: f64,
    origin: (i64, i64),
) -> (menu::Coverage, i64, i64) {
    if is_unrotated(angle_deg) {
        return (cov, origin.0, origin.1);
    }
    let (rw, rh, rx, ry, map) = rotated_grid(cov.width, cov.height, angle_deg, pixel_aspect, origin);
    let mut out = menu::Coverage::new(rw, rh);
    for qy in 0..rh {
        for qx in 0..rw {
            let (sx, sy) = map(qx, qy);
            let v = sample_coverage_bilinear(&cov, sx, sy);
            if v > 0.0 {
                out.data[(qy * rw + qx) as usize] = v;
            }
        }
    }
    (out, rx, ry)
}

/// An element's box on the TV frame: `(x, y, w, h)`.
pub(crate) fn frame_box(e: &Element, canvas: Canvas, frame: impl Into<MenuFrame>) -> (i64, i64, u32, u32) {
    let frame = frame.into();
    let (fw, fh) = (frame.width, frame.height);
    let (sx, sy) = (fw as f64 / canvas.width as f64, fh as f64 / canvas.height as f64);
    let x = (e.x * sx).round() as i64;
    let y = (e.y * sy).round() as i64;
    let w = ((e.w * sx).round() as u32).max(1);
    let h = ((e.h * sy).round() as u32).max(1);
    (x, y, w, h)
}

/// Font size on the frame (texts scale with the canvas height).
pub(crate) fn frame_font_size(size: f32, canvas: Canvas, frame: impl Into<MenuFrame>) -> f32 {
    size * frame.into().height as f32 / canvas.height as f32
}

/// Renders a text element into a `w` x `h` box and returns it with the glyph coverage (box
/// coordinates, for the highlight mask). Paint order: box fill, shadow, outline, text. The element
/// opacity is applied by the caller's blit; `bgOpacity` is baked into the box fill. Lengths are
/// canvas units scaled like font sizes, the default 2-unit shadow offset included (on a DVD canvas,
/// whose height is the frame's, it stays the historic 2 pixels).
pub(crate) fn draw_text_element(
    content: &Content,
    w: u32,
    h: u32,
    canvas: Canvas,
    frame: impl Into<MenuFrame>,
) -> (RgbaImage, menu::Coverage) {
    let frame = frame.into();
    let f = text_squeeze(frame);
    if f == 1.0 {
        return draw_text_square(content, w, h, canvas, frame);
    }
    // Drawn on square pixels `f` times wider, then squeezed into the anamorphic box.
    let (img, cov) = draw_text_square(content, ((w as f64 * f).round() as u32).max(1), h, canvas, frame);
    let (sw, mut out_img, mut out_cov) = (img.width(), RgbaImage::new(w, h), menu::Coverage::new(w, h));
    for y in 0..h {
        for x in 0..w {
            // Box filter over the source columns this pixel covers, colour premultiplied by alpha.
            let (end, mut c) = ((x + 1) as f64 * f, x as f64 * f);
            let (mut acc, mut cv) = ([0.0f64; 4], 0.0f64);
            while c < end - 1e-9 {
                let next = (c.floor() + 1.0).min(end);
                let (sx, wt) = ((c.floor() as u32).min(sw - 1), next - c);
                let p = img.get_pixel(sx, y).0;
                let al = p[3] as f64 * wt;
                for (k, a) in acc.iter_mut().take(3).enumerate() {
                    *a += p[k] as f64 * al;
                }
                acc[3] += al;
                cv += cov.at(sx as i64, y as i64) as f64 * wt;
                c = next;
            }
            let rgb = |k: usize| if acc[3] > 0.0 { (acc[k] / acc[3]).round() as u8 } else { 0 };
            out_img.put_pixel(x, y, image::Rgba([rgb(0), rgb(1), rgb(2), (acc[3] / f).round().min(255.0) as u8]));
            out_cov.data[(y * w + x) as usize] = (cv / f) as f32;
        }
    }
    (out_img, out_cov)
}

/// Horizontal text squeeze of `frame`: its pixel aspect on anamorphic (16:9 DVD) frames, else 1.
/// shortcut: 4:3 DVD text keeps square-pixel glyphs (PAL 7 % wide, NTSC 11 % narrow) so the
/// existing menus stay byte-identical; drop the threshold to correct them too.
fn text_squeeze(frame: MenuFrame) -> f64 {
    if frame.pixel_aspect > 1.2 { frame.pixel_aspect } else { 1.0 }
}

fn draw_text_square(content: &Content, w: u32, h: u32, canvas: Canvas, frame: MenuFrame) -> (RgbaImage, menu::Coverage) {
    let Content::Text {
        text,
        font,
        size,
        color,
        align,
        bold,
        italic,
        shadow,
        wrap,
        bg_color,
        bg_opacity,
        rx,
        ry,
        padding,
        shadow_color,
        shadow_opacity,
        shadow_x,
        shadow_y,
        shadow_blur,
        outline_color,
        outline_width,
    } = content
    else {
        return (RgbaImage::new(w, h), menu::Coverage::new(w, h));
    };
    let unit = |v: f32| frame_font_size(v, canvas, frame);
    let mut img = RgbaImage::new(w, h);
    if let Some([r, g, b]) = bg_color.as_deref().and_then(parse_color) {
        let a = bg_opacity.unwrap_or(1.0).clamp(0.0, 1.0);
        let (rxp, ryp) = (unit(rx.unwrap_or(0.0)).min(w as f32 / 2.0), unit(ry.unwrap_or(0.0)).min(h as f32 / 2.0));
        for (x, y, p) in img.enumerate_pixels_mut() {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            // Distance into the corner ellipse (1 = on its edge), antialiased over about one pixel.
            let dx = if rxp > 0.0 { (rxp - fx).max(fx - (w as f32 - rxp)).max(0.0) } else { 0.0 };
            let dy = if ryp > 0.0 { (ryp - fy).max(fy - (h as f32 - ryp)).max(0.0) } else { 0.0 };
            let cover = if dx > 0.0 && dy > 0.0 {
                let d = ((dx / rxp).powi(2) + (dy / ryp).powi(2)).sqrt();
                ((1.0 - d) * rxp.min(ryp) + 0.5).clamp(0.0, 1.0)
            } else {
                1.0
            };
            *p = image::Rgba([r, g, b, (cover * a * 255.0).round() as u8]);
        }
    }
    let pad = (unit(padding.unwrap_or(0.0)).round().max(0.0) as u32).min((w.min(h) - 1) / 2);
    let mut cov = menu::text_coverage(
        text,
        &menu::TextBox {
            family: font,
            size_px: unit(*size),
            bold: *bold,
            italic: *italic,
            wrap: *wrap,
            align,
            width: w - 2 * pad,
            height: h - 2 * pad,
        },
    );
    if pad > 0 {
        let mut full = menu::Coverage::new(w, h);
        for y in 0..cov.height {
            let (src, dst) = ((y * cov.width) as usize, ((y + pad) * w + pad) as usize);
            full.data[dst..dst + cov.width as usize].copy_from_slice(&cov.data[src..src + cov.width as usize]);
        }
        cov = full;
    }
    let outline = outline_color
        .as_deref()
        .and_then(parse_color)
        .map(|c| (c, unit(outline_width.unwrap_or(0.0)).round() as u32))
        .filter(|(_, r)| *r > 0);
    let outlined = outline.map(|(_, r)| cov.dilate(r));
    if *shadow {
        let [r, g, b] = shadow_color.as_deref().and_then(parse_color).unwrap_or([0, 0, 0]);
        // Default 170 (0.67 truncated) keeps the historic shadow byte-identical.
        let a = shadow_opacity.map_or(170, |o| (o.clamp(0.0, 1.0) * 255.0).round() as u8);
        let off = |v: &Option<f32>| unit(v.unwrap_or(2.0)).round() as i64;
        let base = outlined.as_ref().unwrap_or(&cov);
        let blurred = shadow_blur.map(unit).filter(|r| *r > 0.0).map(|r| base.blur(r));
        menu::blend_coverage(&mut img, blurred.as_ref().unwrap_or(base), [r, g, b, a], off(shadow_x), off(shadow_y), 255);
    }
    if let (Some((c, _)), Some(o)) = (outline, &outlined) {
        menu::blend_coverage(&mut img, o, [c[0], c[1], c[2], 255], 0, 0, 255);
    }
    let [r, g, b] = parse_color(color).unwrap_or([255, 255, 255]);
    menu::blend_coverage(&mut img, &cov, [r, g, b, 255], 0, 0, 255);
    (img, cov)
}

/// Clip of a video element or background: the external `path` if set, else the title's clip.
/// A file's own sound is never used (menu sound is chosen separately).
pub(crate) fn video_clip(titles: &[LayoutTitle], title: u32, start: Option<f64>, path: Option<&PathBuf>) -> ClipSource {
    match path {
        Some(p) => ClipSource { path: p.clone(), start_secs: start.unwrap_or(0.0).max(0.0), has_audio: false },
        None => clip_of(titles, title, start),
    }
}

pub(crate) fn clip_of(titles: &[LayoutTitle], title: u32, start: Option<f64>) -> ClipSource {
    let t = &titles[title as usize - 1];
    let Some(s) = start else { return t.clip.clone() };
    let keep_inside = |s: f64, dur: f64| s.clamp(0.0, (dur - crate::menu::DEFAULT_MOTION_SECS).max(0.0));
    // A title joined from several files: `s` is on the title's timeline, so pick the file it falls
    // in. Seeking past a file's end with `-stream_loop` decodes the whole file over and over.
    let mut offset = 0.0;
    for (i, (part, dur)) in t.parts.iter().enumerate() {
        if s < offset + dur || i + 1 == t.parts.len() {
            // A clip at a file's very start (a chapter = an episode) would show its black frame and
            // the opening every episode shares: start where a title's default clip does, 10 % in.
            let local = if s - offset < 1.0 { (dur * 0.1).min(300.0) } else { s - offset };
            return ClipSource { start_secs: part.start_secs + keep_inside(local, *dur), ..part.clone() };
        }
        offset += dur;
    }
    ClipSource { start_secs: keep_inside(s, t.duration_secs), ..t.clip.clone() }
}

/// Box of an element in frame pixels (keys scale like [`frame_box`], but stay fractional).
fn frame_key(k: &ElementKey, canvas: Canvas, tv: TvStandard) -> ElementKey {
    let (fw, fh) = tv.size();
    let (sx, sy) = (fw as f64 / canvas.width as f64, fh as f64 / canvas.height as f64);
    ElementKey { x: k.x * sx, y: k.y * sy, w: k.w * sx, h: k.h * sy, ..*k }
}

struct PageOutput {
    files: MenuPageFiles,
    buttons: Vec<MenuButton>,
    motion: bool,
    warnings: Vec<String>,
}

struct RenderCustomPageParams<'a> {
    layout: &'a CustomLayout,
    menu: &'a CustomMenu,
    commands: &'a [Option<String>],
    titles: &'a [LayoutTitle],
    tv: TvStandard,
    frame: MenuFrame,
    out_dir: &'a Path,
    prefix: &'a str,
    default_secs: f64,
}

#[derive(Clone, Copy)]
struct RectBox {
    x: i64,
    y: i64,
    w: i64,
    h: i64,
}

impl RectBox {
    fn new(x: i64, y: i64, w: u32, h: u32) -> Self {
        Self { x, y, w: w as i64, h: h as i64 }
    }
    fn intersects(self, o: Self) -> bool {
        self.x < o.x + o.w && o.x < self.x + self.w && self.y < o.y + o.h && o.y < self.y + self.h
    }
}

enum BuiltLayer {
    Image { img: RgbaImage, rects: Vec<RectBox> },
    Video { layer: MenuLayer, rect: RectBox, intro_slot: bool },
}

/// Accumulates menu layers while collapsing non-overlapping static PNG layers across video slots
/// without changing z-order, so ffmpeg runs fewer `overlay` passes per frame.
pub(crate) struct LayerStack {
    fw: u32,
    fh: u32,
    layers: Vec<BuiltLayer>,
    slot_count: usize,
}

impl LayerStack {
    pub(crate) fn new(fw: u32, fh: u32) -> Self {
        Self { fw, fh, layers: Vec::new(), slot_count: 0 }
    }

    pub(crate) fn draw(&mut self, img: &RgbaImage, rx: i64, ry: i64, opacity: u8) {
        if opacity == 0 {
            return;
        }
        let r = RectBox::new(rx, ry, img.width(), img.height());
        let mut best_img: Option<usize> = None;
        let mut idx = self.layers.len();
        while idx > 0 {
            match &self.layers[idx - 1] {
                BuiltLayer::Video { rect, .. } => {
                    if rect.intersects(r) {
                        break;
                    }
                    idx -= 1;
                }
                BuiltLayer::Image { rects, .. } => {
                    best_img = Some(idx - 1);
                    if rects.iter().any(|sr| sr.intersects(r)) {
                        break;
                    }
                    idx -= 1;
                }
            }
        }
        if let Some(k) = best_img {
            if let BuiltLayer::Image { img: dst, rects } = &mut self.layers[k] {
                menu::blit(dst, img, rx, ry, opacity);
                rects.push(r);
            }
        } else {
            let mut dst = RgbaImage::new(self.fw, self.fh);
            menu::blit(&mut dst, img, rx, ry, opacity);
            self.layers.push(BuiltLayer::Image { img: dst, rects: vec![r] });
        }
    }

    pub(crate) fn push_video(&mut self, layer: MenuLayer, x: i64, y: i64, w: u32, h: u32, intro_slot: bool) -> Option<usize> {
        let slot_idx = if intro_slot {
            let i = self.slot_count;
            self.slot_count += 1;
            Some(i)
        } else {
            None
        };
        self.layers.push(BuiltLayer::Video { layer, rect: RectBox::new(x, y, w, h), intro_slot });
        slot_idx
    }

    pub(crate) fn finish(self, out_dir: &Path, prefix: &str) -> Result<(Vec<MenuLayer>, Vec<usize>), LayoutError> {
        let io = |p: &Path, e: &dyn fmt::Display| LayoutError(vec![format!("{}: {e}", p.display())]);
        let mut out = Vec::with_capacity(self.layers.len());
        let mut slots = Vec::with_capacity(self.slot_count);
        let mut layer_no = 0;
        let mut after_video = false;
        for b in self.layers {
            match b {
                BuiltLayer::Image { img, rects } => {
                    let path = out_dir.join(format!("{prefix}_l{layer_no}.png"));
                    layer_no += 1;
                    // Layers above a video are blended on every motion frame: crop them to what was
                    // drawn so ffmpeg does not blend a full-screen transparent frame per label.
                    let bbox = rects.iter().fold(None, |acc: Option<(i64, i64, i64, i64)>, r| {
                        let (x0, y0) = (r.x.max(0), r.y.max(0));
                        let (x1, y1) = ((r.x + r.w).min(self.fw as i64), (r.y + r.h).min(self.fh as i64));
                        if x1 <= x0 || y1 <= y0 {
                            return acc;
                        }
                        Some(acc.map_or((x0, y0, x1, y1), |a| (a.0.min(x0), a.1.min(y0), a.2.max(x1), a.3.max(y1))))
                    });
                    match bbox.filter(|_| after_video) {
                        Some((x0, y0, x1, y1)) => {
                            let (w, h) = ((x1 - x0) as u32, (y1 - y0) as u32);
                            image::imageops::crop_imm(&img, x0 as u32, y0 as u32, w, h)
                                .to_image()
                                .save(&path)
                                .map_err(|e| io(&path, &e))?;
                            out.push(MenuLayer::ImageAt { path, x: x0 as u32, y: y0 as u32 });
                        }
                        None => {
                            img.save(&path).map_err(|e| io(&path, &e))?;
                            out.push(MenuLayer::Image(path));
                        }
                    }
                }
                BuiltLayer::Video { layer, intro_slot, .. } => {
                    after_video = true;
                    if intro_slot {
                        slots.push(out.len());
                    }
                    out.push(layer);
                }
            }
        }
        Ok((out, slots))
    }
}

fn render_custom_page(p: RenderCustomPageParams<'_>) -> Result<PageOutput, LayoutError> {
    let RenderCustomPageParams { layout, menu, commands, titles, tv, frame, out_dir, prefix, default_secs } = p;
    let io = |p: &Path, e: &dyn fmt::Display| LayoutError(vec![format!("{}: {e}", p.display())]);
    let (fw, fh) = (frame.width, frame.height);
    let canvas = layout.canvas;
    let mut warnings = Vec::new();
    let mut stack = LayerStack::new(fw, fh);

    let has_intro = layout.animations && menu.intro_secs.is_some_and(|s| s > 0.0);
    let mut sprites: Vec<menu_anim::Sprite> = Vec::new();

    // Button colours: with one pair, pixel value 1 is the colour and 2 its half-transparent
    // edge (smooth text outlines); with several pairs every pair gets its own value 1..=3.
    let alpha = (layout.highlight.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
    let pairs = color_pairs(layout, menu);
    let (highlight_palette, select_palette) = match pairs.as_slice() {
        [] | [_] => {
            let (hl, sel) = pairs.first().copied().unwrap_or_else(|| {
                (parse_color(&layout.highlight.color).unwrap_or([255, 210, 0]), parse_color(&layout.highlight.select_color).unwrap_or([255, 106, 0]))
            });
            let palette = |c: [u8; 3]| [[0, 0, 0, 0], [c[0], c[1], c[2], alpha], [c[0], c[1], c[2], alpha / 2], [0, 0, 0, 0]];
            (palette(hl), palette(sel))
        }
        _ => {
            let mut hl = [[0u8; 4]; 4];
            let mut sel = [[0u8; 4]; 4];
            for (i, (h, s)) in pairs.iter().take(MAX_COLOR_PAIRS).enumerate() {
                hl[i + 1] = [h[0], h[1], h[2], alpha];
                sel[i + 1] = [s[0], s[1], s[2], alpha];
            }
            (hl, sel)
        }
    };
    let smooth_edges = pairs.len() <= 1;
    let mut highlight = IndexedImage::new(fw, fh, highlight_palette);
    let mut select = IndexedImage::new(fw, fh, select_palette);
    let mut buttons: Vec<MenuButton> = Vec::new();
    let mut indicator_covs: Vec<(usize, (menu::Coverage, i64, i64))> = Vec::new();

    for (n, e) in menu.elements.iter().enumerate() {
        let (x, y, w, h) = frame_box(e, canvas, frame);
        let unrotated = is_unrotated(e.rotation);
        let opacity = (e.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        // Indicators only add their shape to their button's masks (after this loop).
        let indicator = e.indicator_for.is_some() && !matches!(e.content, Content::Video { .. });
        // Rotated glyph coverage `(cov, origin_x, origin_y)` of a text button, for its highlight shape.
        let mut text_cov: Option<(menu::Coverage, i64, i64)> = None;

        let sprite = |pixels: menu_anim::Pixels, rx: i64, ry: i64, rw: u32, rh: u32| {
            let keys = if unrotated { e.intro.iter().map(|k| frame_key(k, canvas, tv)).collect() } else { Vec::new() };
            menu_anim::Sprite { pixels, rect: (rx as f64, ry as f64, rw as f64, rh as f64), opacity: e.opacity, keys }
        };
        let visible = !indicator && (e.opacity > 0.0 || !e.intro.is_empty());
        let pa = frame.pixel_aspect;

        match &e.content {
            c @ Content::Text { .. } => {
                let (img, cov) = draw_text_element(c, w, h, canvas, frame);
                let (img, rx, ry) = rotate_rgba(img, e.rotation, pa, (x, y));
                let (rw, rh) = img.dimensions();
                if !indicator {
                    stack.draw(&img, rx, ry, opacity);
                }
                if has_intro && visible {
                    sprites.push(sprite(menu_anim::Pixels::Image(img), rx, ry, rw, rh));
                }
                text_cov = Some(rotate_coverage(cov, e.rotation, pa, (x, y)));
            }
            Content::Image { src, fit, crop } => {
                let decoded = menu::open_rgba_cached(Path::new(src)).map_err(|err| io(Path::new(src), &err))?;
                let cropped;
                let src_img: &RgbaImage = match crop {
                    Some(c) => {
                        cropped = crop_normalized(&decoded.0, c);
                        &cropped
                    }
                    None => &decoded.0,
                };
                let fitted = fit_image(src_img, w, h, *fit, pa, false);
                let (img, rx, ry) = rotate_rgba(fitted, e.rotation, pa, (x, y));
                let (rw, rh) = img.dimensions();
                if indicator {
                    text_cov = Some((icon_coverage(&img), rx, ry));
                }
                if !indicator {
                    stack.draw(&img, rx, ry, opacity);
                }
                if has_intro && visible {
                    sprites.push(sprite(menu_anim::Pixels::Image(img), rx, ry, rw, rh));
                }
            }
            Content::Icon { icon, color } => {
                let rgb = parse_color(color).unwrap_or([255, 255, 255]);
                let raw = crate::icons::render_icon(icon, rgb, w, h, pa).unwrap_or_else(|| RgbaImage::new(w, h));
                let cov = icon_coverage(&raw);
                let (img, rx, ry) = rotate_rgba(raw, e.rotation, pa, (x, y));
                let (rw, rh) = img.dimensions();
                if !indicator {
                    stack.draw(&img, rx, ry, opacity);
                }
                if has_intro && visible {
                    sprites.push(sprite(menu_anim::Pixels::Image(img), rx, ry, rw, rh));
                }
                text_cov = Some(rotate_coverage(cov, e.rotation, pa, (x, y)));
            }
            Content::Rect { color, border_color, border_width } => {
                let fill = parse_color(color).unwrap_or([255, 255, 255]);
                let raw = rect_image(fill, rect_border(border_color, border_width, canvas, frame, w, h), w, h, 255);
                let (img, rx, ry) = rotate_rgba(raw, e.rotation, pa, (x, y));
                let (rw, rh) = img.dimensions();
                if indicator {
                    text_cov = Some((icon_coverage(&img), rx, ry));
                }
                if !indicator {
                    stack.draw(&img, rx, ry, opacity);
                }
                if has_intro && visible {
                    sprites.push(sprite(menu_anim::Pixels::Image(img), rx, ry, rw, rh));
                }
            }
            Content::Video { title, start_secs, fit, path } => {
                let vid_rot = video_rotation_deg(e.rotation).unwrap_or(0);
                let layer = MenuLayer::Video {
                    clip: video_clip(titles, *title, *start_secs, path.as_ref()),
                    x: x.max(0) as u32,
                    y: y.max(0) as u32,
                    width: w,
                    height: h,
                    rotation: vid_rot,
                    fit: *fit,
                    opacity: e.opacity,
                };
                if let Some(slot_idx) = stack.push_video(layer, x, y, w, h, has_intro && visible) {
                    sprites.push(sprite(menu_anim::Pixels::Slot { index: slot_idx, width: w, height: h }, x, y, w, h));
                }
            }
        }

        if indicator {
            indicator_covs.extend(text_cov.map(|c| (n, c)));
            continue;
        }
        let Some(cmd) = commands.get(n).cloned().flatten() else { continue };
        let Some(rect) = button_rect(e, canvas, frame) else {
            warnings.push(format!("{}: button lies outside the picture and was skipped", element_name(e, n)));
            continue;
        };
        // Pixel value of this button's colour pair.
        let value = pairs.iter().position(|p| *p == button_colors(layout, e)).unwrap_or(0).min(MAX_COLOR_PAIRS - 1) as u8 + 1;
        // Highlight shape: the glyphs of a text button, a frame around everything else. Skip if Easter Egg.
        if !e.easter_egg {
            match &text_cov {
                Some((cov, cov_rx, cov_ry)) => {
                    let bounds = if unrotated {
                        (0i64, 0i64, fw as i64, fh as i64)
                    } else {
                        (rect.x0 as i64, rect.y0 as i64, rect.x1 as i64, rect.y1 as i64)
                    };
                    paint_mask(&mut highlight, &mut select, cov, (*cov_rx, *cov_ry), bounds, smooth_edges, value);
                }
                None => {
                    let t = ((rect.x1 - rect.x0).min(rect.y1 - rect.y0) / 20).clamp(2, 6);
                    for py in rect.y0..rect.y1 {
                        for px in rect.x0..rect.x1 {
                            let edge = px < rect.x0 + t || px >= rect.x1 - t || py < rect.y0 + t || py >= rect.y1 - t;
                            if edge {
                                let i = (py * fw + px) as usize;
                                highlight.pixels[i] = value;
                                select.pixels[i] = value;
                            }
                        }
                    }
                }
            }
        }
        buttons.push(MenuButton {
            name: format!("b{}", buttons.len() + 1),
            template_index: n,
            location: "CUSTOM".into(),
            rect,
            action: ButtonAction::Commands(cmd),
            label: None,
            thumbnail: None,
            clip: None,
            nav: Navigation::default(),
            auto_action: e.auto_execute,
        });
    }
    let (layers, slots) = stack.finish(out_dir, prefix)?;
    author::compute_navigation(&mut buttons);
    apply_nav_overrides(menu, &mut buttons);
    // After the navigation, so the D-pad routing stays the one Test Remote shows.
    for (n, (cov, ox, oy)) in &indicator_covs {
        let ind = &menu.elements[*n];
        let target = menu.elements.iter().position(|t| Some(&t.id) == ind.indicator_for.as_ref());
        let Some(b) = target.and_then(|t| buttons.iter_mut().find(|b| b.template_index == t)) else { continue };
        let owner = &menu.elements[b.template_index];
        if owner.easter_egg {
            continue;
        }
        let value = pairs.iter().position(|p| *p == button_colors(layout, owner)).unwrap_or(0).min(MAX_COLOR_PAIRS - 1) as u8 + 1;
        paint_mask(&mut highlight, &mut select, cov, (*ox, *oy), (0, 0, fw as i64, fh as i64), smooth_edges, value);
        if let Some(r) = button_rect(ind, canvas, frame) {
            b.rect = rect_union(b.rect, r);
        }
    }

    let intro = if has_intro {
        let end = sprites.iter().flat_map(|s| s.keys.iter().map(|k| k.t)).fold(0.0f64, f64::max);
        let raw_secs = menu.intro_secs.unwrap_or(0.0);
        let frames = menu_anim::dvd_intro_frames(raw_secs.max(end), tv);
        let rate = menu_anim::dvd_rate(tv);
        let secs = frames as f64 * rate.fps.1 as f64 / rate.fps.0 as f64;
        let ticks = menu_anim::intro_ticks(frames, rate);
        Some(menu_anim::Intro {
            frames,
            secs,
            ticks,
            end,
            sprites,
            slots,
        })
    } else {
        None
    };
    let intro_secs = intro.as_ref().map(|i| i.secs);

    let background = match (&menu.background.video, &menu.background.image) {
        (Some(v), _) => MenuBackground::Video { clip: video_clip(titles, v.title, v.start_secs, v.path.as_ref()), blur: menu.background.blur },
        (None, Some(img)) => MenuBackground::Image { path: PathBuf::from(img), blur: menu.background.blur },
        (None, None) => MenuBackground::Color(parse_color(&menu.background.color).unwrap_or([0, 0, 0])),
    };
    let audio = match &menu.audio {
        MenuSound::None => None,
        MenuSound::File { path } => Some(ClipSource { path: path.into(), start_secs: 0.0, has_audio: true }),
        MenuSound::Title { title, start_secs } => {
            let clip = clip_of(titles, *title, *start_secs);
            if clip.has_audio {
                Some(clip)
            } else {
                warnings.push(format!("Title {title} has no audio – the menu stays silent"));
                None
            }
        }
    };
    let moving = intro.is_some()
        || matches!(background, MenuBackground::Video { .. })
        || layers.iter().any(|l| matches!(l, MenuLayer::Video { .. }))
        || audio.is_some();
    let loop_secs = menu.duration_secs.unwrap_or(default_secs).clamp(1.0, 600.0);
    let total_motion_secs = match &intro {
        Some(i) => Some(i.secs + if moving { loop_secs } else { 1.0 }),
        None => moving.then_some(loop_secs),
    };

    let hl_name = format!("{prefix}_hl.png");
    let sel_name = format!("{prefix}_sel.png");
    let xml_path = out_dir.join(format!("{prefix}_spumux.xml"));
    highlight.write_png(&out_dir.join(&hl_name)).map_err(|e| io(&out_dir.join(&hl_name), &e))?;
    select.write_png(&out_dir.join(&sel_name)).map_err(|e| io(&out_dir.join(&sel_name), &e))?;
    std::fs::write(&xml_path, author::spumux_xml(tv, &hl_name, &sel_name, &buttons, intro_secs.unwrap_or(0.0))).map_err(|e| io(&xml_path, &e))?;
    let letterbox_xml = write_letterbox(LetterboxParams {
        out_dir,
        prefix,
        tv,
        frame,
        highlight: &highlight,
        select: &select,
        buttons: &buttons,
        start_secs: intro_secs.unwrap_or(0.0),
    })?;
    let files = MenuPageFiles {
        background: out_dir.join(&hl_name),
        highlight: out_dir.join(&hl_name),
        select: out_dir.join(&sel_name),
        spumux_xml: xml_path,
        vob: format!("{prefix}.mpg"),
        foreground: None,
        video_slots: vec![],
        motion_secs: total_motion_secs,
        audio,
        custom: Some(CustomMenuMedia { background, overlay: menu.background.overlay, layers }),
        intro,
        intro_fill: [0; 3],
        frame,
        letterbox_xml,
    };
    Ok(PageOutput { files, buttons, motion: moving, warnings })
}

/// Row `y` of a 16:9 frame of height `h` in letterbox display on a 4:3 TV: full width, 3/4
/// height, centred (DVD-Video display mode "letterbox"; the player scales the video, not the
/// subpicture, so the letterbox highlight is its own stream).
fn letterbox_y(y: u32, h: u32) -> f64 {
    h as f64 / 8.0 + y as f64 * 0.75
}

/// `r` in letterbox display, with the even rows [`button_rect`] keeps.
fn letterbox_rect(r: Rect, h: u32) -> Rect {
    let y0 = letterbox_y(r.y0, h).floor() as u32 & !1;
    let y1 = ((letterbox_y(r.y1, h).ceil() as u32 + 1) & !1).min(h);
    Rect { y0, y1, ..r }
}

/// `m` squeezed into letterbox display; a row keeps any painted pixel of the rows it covers.
fn letterbox_mask(m: &IndexedImage) -> IndexedImage {
    let (w, h) = (m.width, m.height);
    let mut out = IndexedImage::new(w, h, m.palette);
    let top = h / 8;
    for t in 0..h * 3 / 4 {
        let rows = t * 4 / 3..((t + 1) * 4).div_ceil(3).min(h);
        for x in 0..w {
            let v = rows.clone().map(|sy| m.get(x, sy)).find(|&v| v != menu::IDX_BACKGROUND).unwrap_or(menu::IDX_BACKGROUND);
            out.pixels[((top + t) * w + x) as usize] = v;
        }
    }
    out
}

struct LetterboxParams<'a> {
    out_dir: &'a Path,
    prefix: &'a str,
    tv: TvStandard,
    frame: MenuFrame,
    highlight: &'a IndexedImage,
    select: &'a IndexedImage,
    buttons: &'a [MenuButton],
    start_secs: f64,
}

/// 16:9 frames: writes the letterbox highlight (`{prefix}_lb_hl.png`, `_lb_sel.png`) and its
/// spumux XML (subpicture stream 1, see `author::menu_pgcs`); `None` for 4:3.
fn write_letterbox(p: LetterboxParams<'_>) -> Result<Option<PathBuf>, LayoutError> {
    let LetterboxParams { out_dir, prefix, tv, frame, highlight, select, buttons, start_secs } = p;
    if !frame.is_wide() || buttons.is_empty() {
        return Ok(None);
    }
    let io = |p: &Path, e: &dyn fmt::Display| LayoutError(vec![format!("{}: {e}", p.display())]);
    let (hl_name, sel_name) = (format!("{prefix}_lb_hl.png"), format!("{prefix}_lb_sel.png"));
    let xml_path = out_dir.join(format!("{prefix}_lb_spumux.xml"));
    for (img, name) in [(highlight, &hl_name), (select, &sel_name)] {
        letterbox_mask(img).write_png(&out_dir.join(name)).map_err(|e| io(&out_dir.join(name), &e))?;
    }
    let lb: Vec<MenuButton> = buttons.iter().map(|b| MenuButton { rect: letterbox_rect(b.rect, frame.height), ..b.clone() }).collect();
    std::fs::write(&xml_path, author::spumux_xml(tv, &hl_name, &sel_name, &lb, start_secs)).map_err(|e| io(&xml_path, &e))?;
    Ok(Some(xml_path))
}

/// Paints a coverage at `origin` into both button masks, clipped to `bounds` (`x0, y0, x1, y1`):
/// with one colour pair as pixel value 1 plus value 2 for soft edges, else as the pair's `value`.
fn paint_mask(
    highlight: &mut IndexedImage,
    select: &mut IndexedImage,
    cov: &menu::Coverage,
    origin: (i64, i64),
    bounds: (i64, i64, i64, i64),
    smooth_edges: bool,
    value: u8,
) {
    let fw = highlight.width;
    let (min_x, min_y, max_x, max_y) = bounds;
    for py in 0..cov.height {
        for px in 0..cov.width {
            let v = cov.at(px as i64, py as i64);
            let idx = if smooth_edges {
                if v >= 0.5 { 1 } else if v >= 0.15 { 2 } else { 0 }
            } else if v >= 0.35 {
                value
            } else {
                0
            };
            let (tx, ty) = (origin.0 + px as i64, origin.1 + py as i64);
            if idx > 0 && tx >= min_x && ty >= min_y && tx < max_x && ty < max_y {
                let i = (ty as u32 * fw + tx as u32) as usize;
                highlight.pixels[i] = idx;
                select.pixels[i] = idx;
            }
        }
    }
}

/// Renders the FastPlay announcement page (VMGM Menu 1).
fn render_fastplay_page(
    fp: &FastPlayConfig,
    main_menu_target: FastPlayMenuTarget,
    titles: &[LayoutTitle],
    tv: TvStandard,
    frame: MenuFrame,
    out_dir: &Path,
) -> Result<(MenuSpec, MenuPageFiles), LayoutError> {
    let io = |p: &Path, e: &dyn fmt::Display| LayoutError(vec![format!("{}: {e}", p.display())]);
    let (fw, fh) = (frame.width, frame.height);
    let prefix = "cm_fastplay";

    let (background, overlay) = match &fp.splash {
        Some(bg) => {
            let b = match (&bg.video, &bg.image) {
                (Some(v), _) => MenuBackground::Video { clip: video_clip(titles, v.title, v.start_secs, v.path.as_ref()), blur: bg.blur },
                (None, Some(img)) => MenuBackground::Image { path: PathBuf::from(img), blur: bg.blur },
                (None, None) => MenuBackground::Color(parse_color(&bg.color).unwrap_or([16, 20, 32])),
            };
            (b, bg.overlay)
        }
        None => (MenuBackground::Color([16, 20, 32]), BackgroundOverlay::None),
    };

    let audio = match &fp.audio {
        MenuSound::None => None,
        MenuSound::File { path } => Some(ClipSource { path: path.into(), start_secs: 0.0, has_audio: true }),
        MenuSound::Title { title, start_secs } => {
            let clip = clip_of(titles, *title, *start_secs);
            if clip.has_audio { Some(clip) } else { None }
        }
    };

    let mut layers: Vec<MenuLayer> = Vec::new();
    if fp.splash.is_none() {
        let mut img = RgbaImage::new(fw, fh);
        let font = "Arial";
        let cov_title = menu::text_coverage(
            "FastPlay",
            &menu::TextBox { family: font, size_px: 40.0, bold: true, italic: false, wrap: false, align: "center", width: fw, height: 60 },
        );
        menu::blend_coverage(&mut img, &cov_title, [255, 255, 255, 255], 0, (fh * 20 / 100) as i64, 255);

        let cov_sub = menu::text_coverage(
            "Playback starts shortly...",
            &menu::TextBox { family: font, size_px: 24.0, bold: false, italic: false, wrap: false, align: "center", width: fw, height: 40 },
        );
        menu::blend_coverage(&mut img, &cov_sub, [200, 200, 200, 255], 0, (fh * 35 / 100) as i64, 255);

        let b1_cov = menu::text_coverage(
            "FastPlay",
            &menu::TextBox { family: font, size_px: 28.0, bold: true, italic: false, wrap: false, align: "center", width: fw * 34 / 100, height: fh * 12 / 100 },
        );
        menu::blend_coverage(&mut img, &b1_cov, [255, 255, 255, 255], (fw * 12 / 100) as i64, (fh * 76 / 100) as i64, 255);

        let b2_cov = menu::text_coverage(
            "Main menu",
            &menu::TextBox { family: font, size_px: 28.0, bold: true, italic: false, wrap: false, align: "center", width: fw * 34 / 100, height: fh * 12 / 100 },
        );
        menu::blend_coverage(&mut img, &b2_cov, [255, 255, 255, 255], (fw * 54 / 100) as i64, (fh * 76 / 100) as i64, 255);

        let text_path = out_dir.join(format!("{prefix}_text.png"));
        img.save(&text_path).map_err(|e| io(&text_path, &e))?;
        layers.push(MenuLayer::Image(text_path));
    }

    let alpha = 216u8;
    let hl_palette = [[0, 0, 0, 0], [255, 210, 0, alpha], [255, 210, 0, alpha / 2], [0, 0, 0, 0]];
    let sel_palette = [[0, 0, 0, 0], [255, 106, 0, alpha], [255, 106, 0, alpha / 2], [0, 0, 0, 0]];
    let mut highlight = IndexedImage::new(fw, fh, hl_palette);
    let mut select = IndexedImage::new(fw, fh, sel_palette);

    let b1_rect = Rect {
        x0: ((fw * 12 / 100) & !1),
        y0: ((fh * 74 / 100) & !1),
        x1: (((fw * 46 / 100) | 1).min(fw - 1)),
        y1: (((fh * 88 / 100) | 1).min(fw - 1)),
    };
    let b2_rect = Rect {
        x0: ((fw * 54 / 100) & !1),
        y0: ((fh * 74 / 100) & !1),
        x1: (((fw * 88 / 100) | 1).min(fw - 1)),
        y1: (((fh * 88 / 100) | 1).min(fw - 1)),
    };

    let draw_box = |img: &mut IndexedImage, r: Rect| {
        let t = 3u32;
        for py in r.y0..r.y1 {
            for px in r.x0..r.x1 {
                if px < r.x0 + t || px >= r.x1 - t || py < r.y0 + t || py >= r.y1 - t {
                    let idx = (py * fw + px) as usize;
                    img.pixels[idx] = 1;
                }
            }
        }
    };
    draw_box(&mut highlight, b1_rect);
    draw_box(&mut highlight, b2_rect);
    draw_box(&mut select, b1_rect);
    draw_box(&mut select, b2_rect);

    let main_menu_cmd = match main_menu_target {
        FastPlayMenuTarget::VtsmRoot => format!("g1 = 0; jump titleset {} menu;", fp.target_title),
        FastPlayMenuTarget::VmgmMain => "g1 = 0; jump menu 2;".to_string(),
    };

    let buttons = vec![
        MenuButton {
            name: "b1".into(),
            template_index: 0,
            location: "CUSTOM".into(),
            rect: b1_rect,
            action: ButtonAction::Commands(format!("g1 = 0; jump title {};", fp.target_title)),
            label: Some("FastPlay".into()),
            thumbnail: None,
            clip: None,
            nav: Navigation { right: Some("b2".into()), ..Default::default() },
            auto_action: false,
        },
        MenuButton {
            name: "b2".into(),
            template_index: 1,
            location: "CUSTOM".into(),
            rect: b2_rect,
            action: ButtonAction::Commands(main_menu_cmd),
            label: Some("Main menu".into()),
            thumbnail: None,
            clip: None,
            nav: Navigation { left: Some("b1".into()), ..Default::default() },
            auto_action: false,
        },
    ];

    let hl_name = format!("{prefix}_hl.png");
    let sel_name = format!("{prefix}_sel.png");
    let xml_path = out_dir.join(format!("{prefix}_spumux.xml"));
    highlight.write_png(&out_dir.join(&hl_name)).map_err(|e| io(&out_dir.join(&hl_name), &e))?;
    select.write_png(&out_dir.join(&sel_name)).map_err(|e| io(&out_dir.join(&sel_name), &e))?;
    std::fs::write(&xml_path, author::spumux_xml(tv, &hl_name, &sel_name, &buttons, 0.0)).map_err(|e| io(&xml_path, &e))?;
    let letterbox_xml = write_letterbox(LetterboxParams {
        out_dir,
        prefix,
        tv,
        frame,
        highlight: &highlight,
        select: &select,
        buttons: &buttons,
        start_secs: 0.0,
    })?;

    let moving = matches!(background, MenuBackground::Video { .. }) || audio.is_some();
    let duration = fp.timeout_secs as f64;

    let spec = MenuSpec {
        vob: format!("{prefix}.mpg"),
        buttons,
        entry: None,
        motion: moving,
        pre: Some("g1 = 0; g2 = 0;".to_string()),
        intro_secs: None,
        pause_secs: Some(fp.timeout_secs),
        post: Some(format!("jump title {};", fp.target_title)),
    };
    let files = MenuPageFiles {
        background: out_dir.join(&hl_name),
        highlight: out_dir.join(&hl_name),
        select: out_dir.join(&sel_name),
        spumux_xml: xml_path,
        vob: format!("{prefix}.mpg"),
        foreground: None,
        video_slots: vec![],
        motion_secs: moving.then_some(duration),
        audio,
        custom: Some(CustomMenuMedia { background, overlay, layers }),
        intro: None,
        intro_fill: [0; 3],
        frame,
        letterbox_xml,
    };
    Ok((spec, files))
}

/// Still time of the page cell and post command for a menu's play mode (`None, None` = loop as
/// before). `Once` holds the last frame forever (255 = infinite still, the post never runs);
/// `OnceActivate` holds `timeout_secs` and then runs the start button's command (the button
/// focused on entry: the first one without auto-execute, see [`focus_pre`]). With an intro both
/// apply to the page cell after it.
fn play_mode_end(menu: &CustomMenu, buttons: &[MenuButton], ctx: author::CommandContext) -> (Option<u8>, Option<String>) {
    match menu.play_mode.unwrap_or_default() {
        MenuPlayMode::Loop => (None, None),
        MenuPlayMode::Once => (Some(255), None),
        MenuPlayMode::OnceActivate => {
            let secs = menu.timeout_secs.unwrap_or(0.0).round().clamp(0.0, 254.0) as u8;
            (Some(secs), buttons.iter().find(|b| !b.auto_action).map(|b| b.action.command(ctx)))
        }
    }
}

/// Validates the layout, plans its navigation and renders every menu into `out_dir`
/// (`cm<NN>_*` files). `default_secs` is the loop length of moving menus without their own.
pub fn build_custom_menus(
    layout: &CustomLayout,
    titles: &[LayoutTitle],
    tv: TvStandard,
    out_dir: &Path,
    default_secs: f64,
) -> Result<CustomMenus, LayoutError> {
    validate(layout, titles, tv)?;
    let frame = tv.menu_frame(layout.menu_aspect());
    let has_fastplay = layout.fast_play.as_ref().is_some_and(|fp| fp.enabled);
    let vmgm_base = if has_fastplay { 2 } else { 1 };
    let nav = plan_navigation_with_offset(layout, titles, vmgm_base)?;
    let rendered: Vec<PageOutput> = layout
        .menus
        .par_iter()
        .enumerate()
        .map(|(i, m)| {
            let prefix = format!("cm{:02}", i + 1);
            render_custom_page(RenderCustomPageParams {
                layout,
                menu: m,
                commands: &nav.commands[i],
                titles,
                tv,
                frame,
                out_dir,
                prefix: &prefix,
                default_secs,
            })
        })
        .collect::<Result<_, _>>()?;

    let mut vmgm_menus = Vec::new();
    let mut titleset_menus: Vec<Vec<MenuSpec>> = vec![Vec::new(); titles.len()];
    for (t, d) in nav.dispatchers.iter().enumerate() {
        if let Some(d) = d {
            titleset_menus[t].push(MenuSpec::commands(d.clone(), Some("root")));
        }
    }
    let mut pages = Vec::new();
    let mut warnings = Vec::new();

    if let Some(fp) = layout.fast_play.as_ref().filter(|fp| fp.enabled) {
        let (fp_spec, fp_files) = render_fastplay_page(fp, fp.menu_target, titles, tv, frame, out_dir)?;
        vmgm_menus.push(fp_spec.clone());
        pages.push((fp_spec, fp_files));
    }

    // Title menus first (VMGM order), then root menus per title (layout order within a title).
    let mut order: Vec<usize> = (0..layout.menus.len()).collect();
    order.sort_by_key(|&i| match nav.placement[i] {
        Placement::Vmgm(n) => (0, 0, n),
        Placement::Vtsm { title, pgc, .. } => (1, title, pgc),
    });
    for i in order {
        let PageOutput { files, buttons, motion, warnings: w } = rendered[i].clone_parts();
        let base = matches!(nav.placement[i], Placement::Vtsm { .. }).then_some(RESET_DISPATCH);
        let pre = focus_pre(base, &buttons);
        warnings.extend(w.into_iter().map(|w| format!("Menu '{}': {w}", layout.menus[i].name)));
        let ctx = match nav.placement[i] {
            Placement::Vmgm(n) => author::CommandContext { domain: author::Domain::Vmgm, menu: n },
            Placement::Vtsm { pgc, .. } => author::CommandContext { domain: author::Domain::Vtsm, menu: pgc },
        };
        let (pause_secs, post) = play_mode_end(&layout.menus[i], &buttons, ctx);
        match nav.placement[i] {
            Placement::Vmgm(n) => {
                let spec = MenuSpec {
                    vob: files.vob.clone(),
                    buttons,
                    entry: (n == vmgm_base).then(|| "title".to_string()),
                    motion,
                    pre,
                    intro_secs: files.intro.as_ref().map(|i| i.secs),
                    pause_secs,
                    post,
                };
                vmgm_menus.push(spec.clone());
                pages.push((spec, files));
            }
            Placement::Vtsm { title, .. } => {
                let list = &mut titleset_menus[title as usize - 1];
                let spec = MenuSpec {
                    vob: files.vob.clone(),
                    buttons,
                    entry: list.is_empty().then(|| "root".to_string()),
                    motion,
                    pre,
                    intro_secs: files.intro.as_ref().map(|i| i.secs),
                    pause_secs,
                    post,
                };
                list.push(spec.clone());
                pages.push((spec, files));
            }
        }
    }
    for bridge in &nav.bridges {
        let spec = MenuSpec {
            vob: bridge.vob.clone(),
            buttons: vec![],
            entry: None,
            motion: true,
            pre: None,
            intro_secs: None,
            pause_secs: Some(0),
            post: Some(bridge.post_cmd.clone()),
        };
        let bg = match &bridge.transition.video {
            VideoAssetSource::File { path, in_point_secs } => MenuBackground::Video {
                clip: ClipSource {
                    path: path.clone(),
                    start_secs: in_point_secs.unwrap_or(0.0),
                    has_audio: false,
                },
                blur: 0.0,
            },
            VideoAssetSource::Title { title, start_secs } => {
                let clip = match titles.get((*title as usize).saturating_sub(1)) {
                    Some(_) => ClipSource { has_audio: false, ..clip_of(titles, *title, Some(start_secs.unwrap_or(0.0))) },
                    None => ClipSource { path: PathBuf::new(), start_secs: start_secs.unwrap_or(0.0), has_audio: false },
                };
                MenuBackground::Video { clip, blur: 0.0 }
            }
        };
        let prefix = bridge.vob.trim_end_matches(".mpg");
        let hl_name = format!("{prefix}_hl.png");
        let sel_name = format!("{prefix}_sel.png");
        let files = MenuPageFiles {
            background: out_dir.join(&hl_name),
            highlight: out_dir.join(&hl_name),
            select: out_dir.join(&sel_name),
            spumux_xml: PathBuf::new(),
            vob: bridge.vob.clone(),
            foreground: None,
            video_slots: vec![],
            motion_secs: Some(bridge.transition.duration_secs),
            audio: None,
            custom: Some(CustomMenuMedia { background: bg, overlay: BackgroundOverlay::None, layers: vec![] }),
            intro: None,
            intro_fill: [0; 3],
            frame,
            letterbox_xml: None,
        };
        match bridge.placement {
            Placement::Vmgm(_) => {
                vmgm_menus.push(spec.clone());
                pages.push((spec, files));
            }
            Placement::Vtsm { title, .. } => {
                titleset_menus[title as usize - 1].push(spec.clone());
                pages.push((spec, files));
            }
        }
    }
    if let Some((_, r)) = &nav.router {
        vmgm_menus.push(MenuSpec::commands(r.clone(), None));
    }
    Ok(CustomMenus {
        vmgm_menus,
        titleset_menus,
        main_menu_pages: nav.main_menu_pages,
        pages,
        title_pre: if has_global_streams(layout) {
            format!("{RESET_DISPATCH} {}", author::GLOBAL_STREAMS)
        } else {
            RESET_DISPATCH.to_string()
        },
        warnings,
    })
}

impl PageOutput {
    fn clone_parts(&self) -> PageOutput {
        PageOutput { files: self.files.clone(), buttons: self.buttons.clone(), motion: self.motion, warnings: self.warnings.clone() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layers_above_a_video_are_cropped_to_what_was_drawn() {
        let dir = std::env::temp_dir().join(format!("layout_crop_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let px = |w, h| RgbaImage::from_pixel(w, h, image::Rgba([255, 0, 0, 255]));
        let mut stack = LayerStack::new(200, 100);
        stack.draw(&px(10, 10), 0, 0, 255); // under the video: stays frame-sized
        let clip = ClipSource { path: "a.mkv".into(), start_secs: 0.0, has_audio: false };
        let video = MenuLayer::Video { clip, x: 20, y: 20, width: 50, height: 50, rotation: 0, fit: Fit::Cover, opacity: 1.0 };
        stack.push_video(video, 20, 20, 50, 50, false);
        stack.draw(&px(30, 8), 30, 30, 255); // label over the video
        stack.draw(&px(20, 5), 50, 35, 255); // overlaps the label: shares its layer, bbox grows
        let (layers, _) = stack.finish(&dir, "t").unwrap();
        assert!(matches!(&layers[0], MenuLayer::Image(_)));
        let MenuLayer::ImageAt { path, x, y } = &layers[2] else { panic!("{:?}", layers[2]) };
        assert_eq!((*x, *y), (30, 30));
        assert_eq!(image::image_dimensions(path).unwrap(), (40, 10));
        std::fs::remove_dir_all(&dir).ok();
    }

    fn titles(n: usize) -> Vec<LayoutTitle> {
        (1..=n)
            .map(|i| LayoutTitle {
                label: format!("Film {i}"),
                chapters: 4,
                duration_secs: 600.0,
                clip: ClipSource { path: format!("film{i}.mkv").into(), start_secs: 60.0, has_audio: true },
                parts: vec![],
                audio_sources: vec![1, 2],
                subtitle_sources: vec![3],
                audio_labels: vec![],
                subtitle_labels: vec![],
            })
            .collect()
    }

    #[test]
    fn clip_of_joined_title_seeks_inside_the_right_file() {
        let part = |p: &str, trim: f64| (ClipSource { path: p.into(), start_secs: trim, has_audio: true }, 300.0);
        let mut t = titles(1);
        t[0].duration_secs = 900.0;
        t[0].parts = vec![part("e1.mp4", 0.0), part("e2.mp4", 5.0), part("e3.mp4", 0.0)];
        let at = |s: f64| {
            let c = clip_of(&t, 1, Some(s));
            (c.path.to_string_lossy().into_owned(), c.start_secs)
        };
        assert_eq!(at(10.0), ("e1.mp4".into(), 10.0));
        assert_eq!(at(0.0), ("e1.mp4".into(), 30.0), "an episode start skips the black frame and the opening");
        assert_eq!(at(300.0), ("e2.mp4".into(), 35.0), "10 % into e2, plus its trim");
        assert_eq!(at(310.0), ("e2.mp4".into(), 15.0), "title time 310 s = 10 s into e2, plus its trim");
        assert_eq!(at(890.0), ("e3.mp4".into(), 275.0), "clamped so the 25 s clip never loops");
        assert_eq!(at(5000.0), ("e3.mp4".into(), 275.0), "past the end stays in the last file");
        // No parts: the old single-file behaviour.
        assert_eq!(clip_of(&titles(1), 1, Some(100.0)).start_secs, 100.0);
    }

    fn text(x: f64, y: f64, label: &str, action: Option<Action>) -> Element {
        Element { indicator_for: None,
            id: label.into(),
            content: Content::Text {
                text: label.into(),
                font: "Arial".into(),
                size: 32.0,
                color: "#FFFFFF".into(),
                align: "center".into(),
                bold: false,
                italic: false,
                shadow: false,
                wrap: false,
                bg_color: None,
                bg_opacity: None,
                rx: None,
                ry: None,
                padding: None,
                shadow_color: None,
                shadow_opacity: None,
                shadow_x: None,
                shadow_y: None,
                shadow_blur: None,
                outline_color: None,
                outline_width: None,
            },
            x,
            y,
            w: 300.0,
            h: 50.0,
            rotation: 0.0,
            opacity: 1.0,
            action,
            highlight: None,
            group: None,
            intro: Vec::new(),
            easter_egg: false,
            nav: None,
            auto_execute: false,
        }
    }

    fn menu(id: &str, role: MenuRole, title: Option<u32>, elements: Vec<Element>) -> CustomMenu {
        CustomMenu { play_mode: None, timeout_secs: None,
            id: id.into(),
            name: id.into(),
            role,
            title,
            background: Background::default(),
            duration_secs: None,
            audio: MenuSound::None,
            intro_secs: None,
            group: None,
            elements,
        }
    }

    fn layout(menus: Vec<CustomMenu>) -> CustomLayout {
        CustomLayout { title_screen: None, chapter_menus: None, aspect: None, version: 1, canvas: Canvas::default(), highlight: Highlight::default(), animations: true, fast_play: None, theme: None, settings_mode: None, menus }
    }

    #[test]
    fn default_menu_audio_only_fills_silent_menus() {
        let mut l = layout(vec![menu("a", MenuRole::Root, None, vec![]), menu("b", MenuRole::Root, None, vec![])]);
        l.menus[1].audio = MenuSound::Title { title: 1, start_secs: None };
        apply_default_menu_audio(&mut l, std::path::Path::new("x.mp3"));
        assert_eq!(l.menus[0].audio, MenuSound::File { path: "x.mp3".into() });
        assert!(matches!(l.menus[1].audio, MenuSound::Title { .. }));
    }

    #[test]
    fn external_video_path_is_optional_and_wins_over_title() {
        // Saved layouts without `path` load unchanged and serialize without it.
        let old: Content = serde_json::from_str(r#"{"type":"video","title":2,"startSecs":5}"#).unwrap();
        assert_eq!(old, Content::Video { title: 2, start_secs: Some(5.0), fit: Fit::Cover, path: None });
        assert!(!serde_json::to_string(&old).unwrap().contains("path"));
        let ext: Content = serde_json::from_str(r#"{"type":"video","path":"C:/clip.mp4","fit":"contain"}"#).unwrap();
        assert!(matches!(&ext, Content::Video { title: 0, path: Some(p), .. } if p == Path::new("C:/clip.mp4")));
        // A file needs no title: `video_clip` must not index `titles` (it is empty here).
        let bg: VideoRef = serde_json::from_str(r#"{"path":"C:/bg.mp4","startSecs":2}"#).unwrap();
        let clip = video_clip(&[], bg.title, bg.start_secs, bg.path.as_ref());
        assert_eq!((clip.path, clip.start_secs, clip.has_audio), (PathBuf::from("C:/bg.mp4"), 2.0, false));
    }

    #[test]
    fn json_round_trip() {
        let json = r##"{
          "version": 1,
          "canvas": {"width": 720, "height": 576},
          "menus": [
            {"id": "main", "name": "Main menu", "role": "title",
             "background": {"color": "#102030", "blur": 6},
             "audio": {"type": "title", "title": 1, "startSecs": 5},
             "elements": [
               {"id": "t1", "type": "text", "text": "Film abspielen", "x": 60, "y": 400, "w": 300, "h": 50,
                "size": 30, "bold": true, "action": {"type": "playTitle", "title": 1}},
               {"id": "v1", "type": "video", "title": 1, "startSecs": 30, "x": 400, "y": 100, "w": 240, "h": 136,
                "action": {"type": "menu", "menu": "kap"}},
               {"id": "all", "type": "text", "text": "Alle", "x": 60, "y": 460, "w": 200, "h": 40,
                "action": {"type": "playAll"}}
             ]},
            {"id": "kap", "name": "Kapitel", "role": "root", "title": 1,
             "elements": [{"type": "text", "text": "Kapitel 2", "x": 60, "y": 100, "w": 300, "h": 50,
                           "action": {"type": "playChapter", "title": 1, "chapter": 2}}]}
          ]
        }"##;
        let l = CustomLayout::from_json(json).unwrap();
        assert_eq!(l.menus.len(), 2);
        assert_eq!(l.menus[0].audio, MenuSound::Title { title: 1, start_secs: Some(5.0) });
        assert!(matches!(&l.menus[0].elements[0].content, Content::Text { bold: true, size, .. } if *size == 30.0));
        assert!(matches!(&l.menus[0].elements[1].content, Content::Video { title: 1, start_secs: Some(s), fit: Fit::Cover, path: None } if *s == 30.0));
        assert_eq!(l.menus[1].elements[0].action, Some(Action::PlayChapter { title: 1, chapter: 2 }));
        let again = CustomLayout::from_json(&serde_json::to_string(&l).unwrap()).unwrap();
        assert_eq!(again, l);
        validate(&l, &titles(1), TvStandard::Pal).unwrap();
        assert!(CustomLayout::from_json("{\"menus\": 3}").is_err());
    }

    #[test]
    fn validation_catches_dvd_limits() {
        let mut rotated_video = text(10.0, 10.0, "", Some(Action::PlayTitle { title: 1 }));
        rotated_video.content = Content::Video { title: 1, start_secs: None, fit: Fit::Cover, path: None };
        rotated_video.rotation = 90.0;
        let mut odd_video = text(10.0, 300.0, "", None);
        odd_video.content = Content::Video { title: 1, start_secs: None, fit: Fit::Cover, path: None };
        odd_video.rotation = 45.0;
        let l = layout(vec![
            menu("m", MenuRole::Title, None, vec![
                rotated_video,
                odd_video,
                text(10.0, 100.0, "C", Some(Action::PlayChapter { title: 1, chapter: 9 })),
                text(10.0, 120.0, "D", Some(Action::menu("nope"))),
                text(500.0, 500.0, "E", Some(Action::PlayTitle { title: 3 })),
            ]),
            menu("r", MenuRole::Root, None, vec![]),
        ]);
        let err = validate(&l, &titles(1), TvStandard::Pal).unwrap_err().0.join("\n");
        assert!(err.contains("cannot be rotated"), "{err}");
        assert!(err.contains("90° steps"), "{err}");
        assert!(err.contains("Chapter 9"), "{err}");
        assert!(err.contains("unknown menu"), "{err}");
        assert!(err.contains("itle 3"), "{err}");
        assert!(err.contains("overlaps"), "C and D overlap: {err}");
        assert!(err.contains("A root menu needs"), "{err}");
        assert!(err.contains("outside"), "E reaches beyond 720x576: {err}");

        // 37 buttons on one page.
        let many: Vec<Element> =
            (0..37).map(|i| Element { w: 15.0, h: 10.0, ..text((i % 9) as f64 * 70.0, (i / 9) as f64 * 40.0, "x", Some(Action::PlayTitle { title: 1 })) }).collect();
        let err = validate(&layout(vec![menu("m", MenuRole::Title, None, many)]), &titles(1), TvStandard::Pal).unwrap_err();
        assert!(err.0.iter().any(|e| e.contains("at most 36")), "{err:?}");
        // Root menus only: no disc start menu.
        let err = validate(&layout(vec![menu("r", MenuRole::Root, Some(1), vec![])]), &titles(1), TvStandard::Pal).unwrap_err();
        assert!(err.0[0].contains("title menu"));
    }

    #[test]
    fn navigation_commands_across_domains() {
        let l = layout(vec![
            menu("main", MenuRole::Title, None, vec![
                text(10.0, 10.0, "play 2", Some(Action::PlayTitle { title: 2 })),
                text(10.0, 70.0, "ch 3 of 1", Some(Action::PlayChapter { title: 1, chapter: 3 })),
                text(10.0, 130.0, "extras of 1", Some(Action::menu("extra1"))),
                text(10.0, 190.0, "all", Some(Action::PlayAll)),
                text(10.0, 250.0, "page 2", Some(Action::menu("main2"))),
            ]),
            menu("main2", MenuRole::Title, None, vec![text(10.0, 10.0, "play 1", Some(Action::PlayTitle { title: 1 }))]),
            menu("root1", MenuRole::Root, Some(1), vec![
                text(10.0, 10.0, "play", Some(Action::PlayTitle { title: 1 })),
                text(10.0, 70.0, "ch 2", Some(Action::PlayChapter { title: 1, chapter: 2 })),
                text(10.0, 130.0, "other film", Some(Action::PlayTitle { title: 2 })),
                text(10.0, 190.0, "back", Some(Action::menu("main"))),
                text(10.0, 250.0, "extras", Some(Action::menu("extra1"))),
                text(10.0, 310.0, "ch 1 of 2", Some(Action::PlayChapter { title: 2, chapter: 1 })),
            ]),
            menu("extra1", MenuRole::Root, Some(1), vec![]),
        ]);
        let nav = plan_navigation(&l, &titles(2)).unwrap();
        assert_eq!(nav.placement[0], Placement::Vmgm(1));
        assert_eq!(nav.placement[1], Placement::Vmgm(2));
        // Title 1 has a dispatcher (chapter 3 and its 2nd root menu are entered from the VMGM).
        assert_eq!(nav.placement[2], Placement::Vtsm { title: 1, pgc: 2, index: 1 });
        assert_eq!(nav.placement[3], Placement::Vtsm { title: 1, pgc: 3, index: 2 });
        assert_eq!(
            nav.dispatchers[0].as_deref(),
            Some("if (g2 eq 3) jump title 1 chapter 3; if (g2 eq 102) jump menu 3; jump menu 2;")
        );
        // Title 2 only gets a chapter jump from outside (root1): dispatcher without root menus.
        assert_eq!(nav.dispatchers[1].as_deref(), Some("if (g2 eq 1) jump title 1 chapter 1; jump vmgm menu 1;"));
        let c = |m: usize, e: usize| nav.commands[m][e].clone().unwrap();
        assert_eq!(c(0, 0), "g1 = 0; jump title 2;");
        assert_eq!(c(0, 1), "g1 = 0; g2 = 3; jump titleset 1 menu;");
        assert_eq!(c(0, 2), "g2 = 102; jump titleset 1 menu;");
        assert_eq!(c(0, 3), "g1 = 1; jump title 1;");
        assert_eq!(c(0, 4), "jump menu 2;");
        // In title 1's VTSM: own title/chapters directly, the rest via the VMGM router (menu 3).
        assert_eq!(c(2, 0), "g1 = 0; jump title 1;");
        assert_eq!(c(2, 1), "g1 = 0; jump title 1 chapter 2;");
        assert_eq!(c(2, 2), "g1 = 0; g3 = 1002; jump vmgm menu 3;");
        assert_eq!(c(2, 3), "jump vmgm menu 1;");
        assert_eq!(c(2, 4), "jump menu 3;");
        assert_eq!(c(2, 5), "g1 = 0; g2 = 1; g3 = 2002; jump vmgm menu 3;");
        assert_eq!(nav.router, Some((3, "if (g3 eq 1002) jump title 2; if (g3 eq 2002) jump titleset 2 menu; jump menu 1;".into())));
        // Playback returns to the first title menu that plays the title.
        assert_eq!(nav.main_menu_pages, vec![1, 1]);
        for cmd in nav.commands.iter().flatten().flatten() {
            assert!(command_count(cmd) <= MAX_PGC_COMMANDS);
        }

        // When a First Play menu occupies VMGM PGC 1 (vmgm_base = 2):
        let nav2 = plan_navigation_with_offset(&l, &titles(2), 2).unwrap();
        assert_eq!(nav2.placement[0], Placement::Vmgm(2));
        assert_eq!(nav2.placement[1], Placement::Vmgm(3));
        assert_eq!(nav2.main_menu_pages, vec![2, 2]);
        assert_eq!(nav2.router, Some((4, "if (g3 eq 1002) jump title 2; if (g3 eq 2002) jump titleset 2 menu; jump menu 2;".into())));
        let c2 = |m: usize, e: usize| nav2.commands[m][e].clone().unwrap();
        assert_eq!(c2(0, 4), "jump menu 3;");
        assert_eq!(c2(2, 3), "jump vmgm menu 2;");
    }

    /// A chapter title's thumbnail opens its root menu instead of playing; playback still returns
    /// to the page showing that thumbnail.
    #[test]
    fn playback_returns_to_the_page_that_opens_the_root_menu() {
        let l = layout(vec![
            menu("p1", MenuRole::Title, None, vec![
                text(10.0, 10.0, "film 1", Some(Action::PlayTitle { title: 1 })),
                text(10.0, 70.0, "next", Some(Action::menu("p2"))),
            ]),
            menu("p2", MenuRole::Title, None, vec![text(10.0, 10.0, "film 2", Some(Action::menu("root2")))]),
            menu("root2", MenuRole::Root, Some(2), vec![text(10.0, 10.0, "play", Some(Action::PlayTitle { title: 2 }))]),
        ]);
        assert_eq!(plan_navigation(&l, &titles(2)).unwrap().main_menu_pages, vec![1, 2]);
    }

    #[test]
    fn dispatcher_command_limit() {
        // 99 chapters of title 1 + 40 root menus targeted from the VMGM → > 128 commands.
        let mut ts = titles(1);
        ts[0].chapters = 99;
        let mut els = Vec::new();
        for ch in 1..=99u32 {
            els.push(Element { w: 8.0, h: 4.0, ..text(((ch - 1) % 30) as f64 * 20.0, ((ch - 1) / 30) as f64 * 10.0, "c", Some(Action::PlayChapter { title: 1, chapter: ch })) });
        }
        let mut menus = vec![menu("main", MenuRole::Title, None, els.clone())];
        for j in 0..40 {
            menus.push(menu(&format!("r{j}"), MenuRole::Root, Some(1), vec![]));
        }
        menus[0].elements.truncate(99);
        let mut l = layout(menus);
        for j in 1..40 {
            l.menus[0].elements.push(Element {
                w: 8.0,
                h: 4.0,
                ..text((j % 30) as f64 * 20.0, 100.0 + (j / 30) as f64 * 10.0, "m", Some(Action::menu(format!("r{j}"))))
            });
        }
        let err = plan_navigation(&l, &ts).unwrap_err();
        assert!(err.0[0].contains("128"), "{err:?}");
    }

    #[test]
    fn settings_menus_and_stream_selection() {
        let l = layout(vec![
            menu("main", MenuRole::Title, None, vec![text(10.0, 10.0, "Einstellungen", Some(Action::menu("set1")))]),
            menu("root1", MenuRole::Root, Some(1), vec![text(10.0, 10.0, "Einstellungen", Some(Action::menu("set1")))]),
            menu("set1", MenuRole::Settings, Some(1), vec![
                text(10.0, 10.0, "Englisch", Some(Action::SetAudio { source: 2 })),
                text(10.0, 70.0, "Deutsch", Some(Action::SetAudio { source: 1 })),
                text(10.0, 130.0, "UT an", Some(Action::SetSubtitle { source: Some(3) })),
                text(10.0, 190.0, "UT aus", Some(Action::SetSubtitle { source: None })),
                text(10.0, 250.0, "Zurück", Some(Action::menu("root1"))),
            ]),
        ]);
        validate(&l, &titles(1), TvStandard::Pal).unwrap();
        let nav = plan_navigation(&l, &titles(1)).unwrap();
        // Settings come after the root menus; the VMGM enters them through the dispatcher.
        assert_eq!(nav.placement[1], Placement::Vtsm { title: 1, pgc: 2, index: 1 });
        assert_eq!(nav.placement[2], Placement::Vtsm { title: 1, pgc: 3, index: 2 });
        assert_eq!(nav.dispatchers[0].as_deref(), Some("if (g2 eq 102) jump menu 3; jump menu 2;"));
        assert_eq!(nav.commands[0][0].as_deref(), Some("g2 = 102; jump titleset 1 menu;"));
        assert_eq!(nav.commands[1][0].as_deref(), Some("jump menu 3;"));
        // Source stream 2 is DVD audio stream 1 (second track), subtitle source 3 is stream 0.
        let c = |e: usize| nav.commands[2][e].clone().unwrap();
        assert_eq!(c(0), "audio = 1; jump menu 3;");
        assert_eq!(c(1), "audio = 0; jump menu 3;");
        assert_eq!(c(2), "subtitle = 64; jump menu 3;");
        assert_eq!(c(3), "subtitle = 0; jump menu 3;");
        assert_eq!(c(4), "jump menu 2;");

        // Stream selection only in a title's own VTSM menus, and only for selected streams.
        let bad = layout(vec![
            menu("main", MenuRole::Title, None, vec![text(10.0, 10.0, "Ton", Some(Action::SetAudio { source: 1 }))]),
            menu("set1", MenuRole::Settings, Some(1), vec![text(10.0, 10.0, "Ton 9", Some(Action::SetAudio { source: 9 }))]),
            menu("set2", MenuRole::Settings, None, vec![]),
        ]);
        let err = validate(&bad, &titles(1), TvStandard::Pal).unwrap_err().0.join("\n");
        assert!(err.contains("only works in the root and settings menus"), "{err}");
        assert!(err.contains("stream #9"), "{err}");
        assert!(err.contains("A settings menu needs"), "{err}");

        // Disc-wide choice: valid in a title (VMGM) menu, stored in g11 / g12, stays on the menu.
        let mut t = titles(2);
        t[1].audio_sources = vec![1];
        t[1].subtitle_sources = vec![];
        let global = layout(vec![
            menu("main", MenuRole::Title, None, vec![
                text(10.0, 10.0, "Audio 2", Some(Action::SetGlobalAudio { track: 2 })),
                text(10.0, 70.0, "Sub 1", Some(Action::SetGlobalSubtitle { track: Some(1) })),
                text(10.0, 130.0, "Sub off", Some(Action::SetGlobalSubtitle { track: None })),
            ]),
            menu("set1", MenuRole::Settings, Some(1), vec![
                text(10.0, 10.0, "Audio", Some(Action::SetAudio { source: 2 })),
                text(10.0, 70.0, "Sub off", Some(Action::SetSubtitle { source: None })),
                text(10.0, 130.0, "Global audio 1", Some(Action::SetGlobalAudio { track: 1 })),
            ]),
        ]);
        validate(&global, &t, TvStandard::Pal).unwrap();
        let nav = plan_navigation(&global, &t).unwrap();
        let c = |m: usize, e: usize| nav.commands[m][e].clone().unwrap();
        assert_eq!(c(0, 0), "g11 = 2; jump menu 1;");
        assert_eq!(c(0, 1), "g12 = 64; jump menu 1;");
        assert_eq!(c(0, 2), "g12 = 1; jump menu 1;");
        // A title's own choice cancels the disc-wide one.
        assert_eq!(c(1, 0), "g11 = 0; audio = 1; jump menu 1;");
        assert_eq!(c(1, 1), "g12 = 0; subtitle = 0; jump menu 1;");
        assert_eq!(c(1, 2), "g11 = 1; jump menu 1;");
        for m in 0..2 {
            for e in 0..3 {
                crate::dvdvm::parse(&c(m, e)).unwrap();
            }
        }
        assert!(has_global_streams(&global) && !has_global_streams(&l));
        // Track 0 and tracks beyond every title's count are rejected.
        let bad = layout(vec![menu("main", MenuRole::Title, None, vec![
            text(10.0, 10.0, "a0", Some(Action::SetGlobalAudio { track: 0 })),
            text(10.0, 70.0, "a3", Some(Action::SetGlobalAudio { track: 3 })),
            text(10.0, 130.0, "s2", Some(Action::SetGlobalSubtitle { track: Some(2) })),
        ])]);
        let err = validate(&bad, &t, TvStandard::Pal).unwrap_err().0;
        assert_eq!(err.len(), 3, "{err:?}");
        assert!(err[0].contains("Audio track 0 does not exist"), "{err:?}");
        assert!(err[2].contains("Subtitle 2 does not exist (the titles have at most 1)"), "{err:?}");
        let json = r#"[{"type": "setGlobalAudio", "track": 2}, {"type": "setGlobalSubtitle", "track": null}]"#;
        assert_eq!(
            serde_json::from_str::<Vec<Action>>(json).unwrap(),
            [Action::SetGlobalAudio { track: 2 }, Action::SetGlobalSubtitle { track: None }]
        );

        // JSON names.
        let json = r#"{"type": "setSubtitle", "source": null}"#;
        assert_eq!(serde_json::from_str::<Action>(json).unwrap(), Action::SetSubtitle { source: None });
        let bg: Background = serde_json::from_str(r#"{"gradientOverlay": "bottomDark"}"#).unwrap();
        assert_eq!(bg.overlay, BackgroundOverlay::BottomDark);
        assert_eq!(serde_json::from_str::<MenuRole>(r#""settings""#).unwrap(), MenuRole::Settings);
    }

    fn with_colors(mut e: Element, hl: &str, sel: &str) -> Element {
        e.highlight = Some(ButtonColors { color: hl.into(), select_color: sel.into() });
        e
    }

    #[test]
    fn word_wrap() {
        let sentence = "Ein ziemlich langer Satz, der nicht in eine Zeile passt";
        let mut e = text(0.0, 0.0, sentence, None);
        e.w = 260.0;
        e.h = 200.0;
        let canvas = Canvas::default();
        // Without wrap: one line (cut with "…" when drawn).
        assert_eq!(element_text_lines(&e, canvas, TvStandard::Pal).unwrap(), vec![sentence.to_string()]);
        let Content::Text { wrap, .. } = &mut e.content else { unreachable!() };
        *wrap = true;
        let lines = element_text_lines(&e, canvas, TvStandard::Pal).unwrap();
        assert!(lines.len() >= 3, "{lines:?}");
        assert_eq!(lines.join(" "), sentence, "only spaces become line breaks");
        // Too little height: the last visible line ends with "…".
        e.h = 76.0; // exactly two lines of 38 px
        let short = element_text_lines(&e, canvas, TvStandard::Pal).unwrap();
        assert_eq!(short.len(), 2, "{short:?}");
        assert!(short[1].ends_with('…'), "{short:?}");
        // A word wider than the box is broken at characters; \n still starts a new line.
        let Content::Text { text: t, .. } = &mut e.content else { unreachable!() };
        *t = "Donaudampfschifffahrtsgesellschaft\nB".into();
        e.w = 120.0;
        e.h = 400.0;
        let long = element_text_lines(&e, canvas, TvStandard::Pal).unwrap();
        assert!(long.len() >= 3 && long.last().unwrap() == "B", "{long:?}");
        assert_eq!(long[..long.len() - 1].concat(), "Donaudampfschifffahrtsgesellschaft");
        assert_eq!(element_text_lines(&text(0.0, 0.0, "x", None), canvas, TvStandard::Pal), Some(vec!["x".to_string()]));
        let mut img = text(0.0, 0.0, "", None);
        img.content = Content::Video { title: 1, start_secs: None, fit: Fit::Cover, path: None };
        assert_eq!(element_text_lines(&img, canvas, TvStandard::Pal), None);
    }

    #[test]
    fn button_color_pairs() {
        let ts = titles(1);
        let b = |y: f64, label: &str| text(10.0, y, label, Some(Action::PlayTitle { title: 1 }));
        // Default + 2 own pairs: allowed; a 4th pair is too many.
        let three = vec![b(10.0, "a"), with_colors(b(80.0, "b"), "#00FF00", "#008000"), with_colors(b(150.0, "c"), "#0000FF", "#000080")];
        assert!(validate(&layout(vec![menu("main", MenuRole::Title, None, three.clone())]), &ts, TvStandard::Pal).is_ok());
        let mut four = three.clone();
        four.push(with_colors(b(220.0, "d"), "#FF00FF", "#800080"));
        let err = validate(&layout(vec![menu("main", MenuRole::Title, None, four)]), &ts, TvStandard::Pal).unwrap_err();
        assert!(err.0.iter().any(|m| m.contains("4 different button colours")), "{err:?}");
        // Same marked colour with another activated colour cannot be told apart.
        let shared = vec![b(10.0, "a"), with_colors(b(80.0, "b"), "#FFD200", "#00FF00")];
        let err = validate(&layout(vec![menu("main", MenuRole::Title, None, shared)]), &ts, TvStandard::Pal).unwrap_err();
        assert!(err.0.iter().any(|m| m.contains("same activation colour")), "{err:?}");
        let bad = vec![with_colors(b(10.0, "a"), "gelb", "#000000")];
        assert!(validate(&layout(vec![menu("main", MenuRole::Title, None, bad)]), &ts, TvStandard::Pal).is_err());
        // Colours on a non-button are ignored by the pair count.
        let l = layout(vec![menu("main", MenuRole::Title, None, vec![b(10.0, "a"), with_colors(text(10.0, 300.0, "Deko", None), "#123456", "#654321")])]);
        assert_eq!(color_pairs(&l, &l.menus[0]).len(), 1);

        // Rendering: every pair gets its own pixel value in both masks.
        let dir = std::env::temp_dir().join(format!("cx_layout_colors_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut picture = with_colors(b(300.0, ""), "#00FF00", "#008000");
        picture.content = Content::Image { src: String::new(), fit: Fit::Stretch, crop: None };
        let png = dir.join("pic.png");
        RgbaImage::from_pixel(4, 4, image::Rgba([9, 9, 9, 255])).save(&png).unwrap();
        picture.content = Content::Image { src: png.to_string_lossy().into_owned(), fit: Fit::Stretch, crop: None };
        let l = layout(vec![menu("main", MenuRole::Title, None, vec![b(10.0, "Erster"), picture])]);
        let out = build_custom_menus(&l, &ts, TvStandard::Pal, &dir, 10.0).unwrap();
        let files = &out.pages[0].1;
        let hl = image::open(&files.highlight).unwrap().to_rgba8();
        let sel = image::open(&files.select).unwrap().to_rgba8();
        assert_eq!(hl.get_pixel(11, 301).0, [0, 255, 0, 204], "frame of the green button");
        assert_eq!(sel.get_pixel(11, 301).0, [0, 128, 0, 204]);
        let glyph = (10..310).flat_map(|x| (10..60).map(move |y| (x, y))).find(|&(x, y)| hl.get_pixel(x, y).0[3] > 0).expect("text glyphs");
        assert_eq!(hl.get_pixel(glyph.0, glyph.1).0, [255, 210, 0, 204], "default pair, no half-transparent edge");
        let colors: std::collections::BTreeSet<[u8; 4]> = hl.pixels().map(|p| p.0).filter(|p| p[3] > 0).collect();
        assert_eq!(colors.len(), 2, "one colour per pair: {colors:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pictures_keep_their_proportions_on_the_tv() {
        // A 16:9 picture "contain"-fitted into a 720×405 box: on a 4:3 PAL screen every pixel is
        // 16/15 wide, so the picture is 675 pixels wide (= 720 on screen) with bars at the sides.
        let img = RgbaImage::from_pixel(160, 90, image::Rgba([255, 0, 0, 255]));
        let pal = TvStandard::Pal.menu_pixel_aspect();
        assert!((pal - 16.0 / 15.0).abs() < 1e-9 && (TvStandard::Ntsc.menu_pixel_aspect() - 8.0 / 9.0).abs() < 1e-9);
        let fitted = fit_image(&img, 720, 405, Fit::Contain, pal, false);
        let visible = (0..720).filter(|&x| fitted.get_pixel(x, 200).0[3] > 0).count();
        assert!((visible as i32 - 675).abs() <= 2, "{visible}");
        // Rotated by 90°: the picture's height becomes the horizontal and is squeezed instead
        // (90 → 84 rows, then scaled ×405/160 like the width: 213 instead of 228 rows).
        let sideways = fit_image(&img, 405, 720, Fit::Contain, pal, true);
        let tall = (0..720).filter(|&y| sideways.get_pixel(200, y).0[3] > 0).count();
        assert!((tall as i32 - 213).abs() <= 2, "{tall}");
        // Stretch fills the box regardless.
        assert!(fit_image(&img, 720, 405, Fit::Stretch, pal, false).pixels().all(|p| p.0[3] == 255));
    }

    #[test]
    fn crop_math_and_cropped_render() {
        let mut img = RgbaImage::from_pixel(40, 20, image::Rgba([255, 0, 0, 255]));
        for y in 0..20 {
            for x in 20..40 {
                img.put_pixel(x, y, image::Rgba([0, 0, 255, 255]));
            }
        }
        let right = crop_normalized(&img, &CropRect { x: 0.5, y: 0.0, w: 0.5, h: 1.0 });
        assert_eq!(right.dimensions(), (20, 20));
        assert_eq!(right.get_pixel(0, 0).0, [0, 0, 255, 255]);
        assert_eq!(crop_normalized(&img, &CropRect { x: 0.9, y: 0.9, w: 5.0, h: 5.0 }).dimensions(), (4, 2), "clamped to the edge");
        assert_eq!(crop_normalized(&img, &CropRect { x: 2.0, y: -1.0, w: 0.0, h: 0.0 }).dimensions(), (1, 1), "at least one pixel");

        let dir = std::env::temp_dir().join(format!("cx_crop_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("two.png");
        img.save(&png).unwrap();
        let mut pic = text(400.0, 40.0, "", None);
        pic.content = Content::Image { src: png.to_string_lossy().into_owned(), fit: Fit::Stretch, crop: Some(CropRect { x: 0.5, y: 0.0, w: 0.5, h: 1.0 }) };
        pic.w = 200.0;
        pic.h = 100.0;
        let l = layout(vec![menu("main", MenuRole::Title, None, vec![pic])]);
        let out = build_custom_menus(&l, &titles(1), TvStandard::Pal, &dir, 15.0).unwrap();
        let media = out.pages[0].1.custom.as_ref().unwrap();
        let MenuLayer::Image(under) = &media.layers[0] else { panic!() };
        let under = image::open(under).unwrap().to_rgba8();
        assert_eq!(under.get_pixel(410, 90).0, [0, 0, 255, 255], "only the blue half is left");
        assert_eq!(under.get_pixel(590, 90).0, [0, 0, 255, 255]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn icon_buttons_highlight_the_icon_shape() {
        let dir = std::env::temp_dir().join(format!("cx_icon_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut ic = text(400.0, 40.0, "", Some(Action::menu("main")));
        ic.content = Content::Icon { icon: "home".into(), color: "#00ff00".into() };
        ic.w = 200.0;
        ic.h = 100.0;
        let mut l = layout(vec![menu("main", MenuRole::Title, None, vec![ic])]);
        assert!(validate(&l, &titles(1), TvStandard::Pal).is_ok());
        let out = build_custom_menus(&l, &titles(1), TvStandard::Pal, &dir, 15.0).unwrap();
        let (spec, files) = &out.pages[0];
        assert_eq!(spec.buttons.len(), 1);
        let hl = image::open(&files.highlight).unwrap().to_rgba8();
        let r = spec.buttons[0].rect;
        assert_eq!(hl.get_pixel(r.x0 + 1, r.y0 + 2).0[3], 0, "no rectangular frame");
        let lit = (r.x0..r.x1).flat_map(|x| (r.y0..r.y1).map(move |y| (x, y))).filter(|&(x, y)| hl.get_pixel(x, y).0[3] > 0).count();
        assert!(lit > 100 && lit < ((r.x1 - r.x0) * (r.y1 - r.y0)) as usize / 2, "icon-shaped mask: {lit}");
        let MenuLayer::Image(under) = &out.pages[0].1.custom.as_ref().unwrap().layers[0] else { panic!() };
        let under = image::open(under).unwrap().to_rgba8();
        assert!(under.pixels().any(|p| p.0 == [0, 255, 0, 255]), "icon drawn in its colour");
        l.menus[0].elements[0].content = Content::Icon { icon: "zzz".into(), color: "#00ff00".into() };
        assert!(validate(&l, &titles(1), TvStandard::Pal).is_err());
        l.menus[0].elements[0].content = Content::Icon { icon: "home".into(), color: "red".into() };
        assert!(validate(&l, &titles(1), TvStandard::Pal).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn old_layouts_load_and_new_fields_stay_out_of_default_output() {
        let l = layout(vec![menu("main", MenuRole::Title, None, vec![])]);
        let json = serde_json::to_string(&l).unwrap();
        assert!(!json.contains("theme") && !json.contains("settingsMode") && !json.contains("group"), "{json}");
        let c: Content = serde_json::from_str(r#"{"type":"icon","icon":"next"}"#).unwrap();
        assert_eq!(c, Content::Icon { icon: "next".into(), color: "#FFFFFF".into() });
    }

    #[test]
    fn renders_layers_masks_and_specs() {
        let dir = std::env::temp_dir().join(format!("cx_layout_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("pic.png");
        RgbaImage::from_pixel(40, 20, image::Rgba([0, 200, 0, 255])).save(&png).unwrap();
        let mut picture = text(400.0, 40.0, "", Some(Action::menu("root")));
        picture.content = Content::Image { src: png.to_string_lossy().into_owned(), fit: Fit::Stretch, crop: None };
        picture.w = 200.0;
        picture.h = 100.0;
        let mut video = text(60.0, 200.0, "", None);
        video.content = Content::Video { title: 1, start_secs: Some(42.0), fit: Fit::Cover, path: None };
        video.rotation = 90.0;
        let caption = text(60.0, 470.0, "Film abspielen", Some(Action::PlayTitle { title: 1 }));
        let l = layout(vec![
            menu("main", MenuRole::Title, None, vec![picture, video, caption]),
            menu("root", MenuRole::Root, Some(1), vec![text(60.0, 60.0, "Zurück", Some(Action::menu("main")))]),
        ]);
        let out = build_custom_menus(&l, &titles(1), TvStandard::Pal, &dir, 15.0).unwrap();
        assert_eq!(out.pages.len(), 2);
        assert_eq!(out.vmgm_menus.len(), 1, "no router needed");
        assert_eq!(out.titleset_menus[0].len(), 1, "no dispatcher: only the first root menu is entered");
        assert_eq!(out.titleset_menus[0][0].entry.as_deref(), Some("root"));
        assert_eq!(out.titleset_menus[0][0].pre.as_deref(), Some(RESET_DISPATCH));
        assert_eq!(out.vmgm_menus[0].entry.as_deref(), Some("title"));
        assert_eq!(out.title_pre, RESET_DISPATCH);

        // Main menu: image layer, video layer, caption layer; moving (video) for 15 s.
        let (spec, files) = &out.pages[0];
        assert!(spec.motion);
        assert_eq!(files.motion_secs, Some(15.0));
        let media = files.custom.as_ref().unwrap();
        assert_eq!(media.background, MenuBackground::Color([0, 0, 0]));
        assert_eq!(media.layers.len(), 2, "non-overlapping static layers collapse into one PNG");
        assert!(matches!(&media.layers[1], MenuLayer::Video { x: 60, y: 200, width: 300, height: 50, rotation: 90, clip, .. } if clip.start_secs == 42.0));
        let MenuLayer::Image(under) = &media.layers[0] else { panic!() };
        let under = image::open(under).unwrap().to_rgba8();
        assert_eq!(under.dimensions(), (720, 576));
        assert_eq!(under.get_pixel(500, 90).0, [0, 200, 0, 255], "picture drawn");
        assert_eq!(under.get_pixel(10, 10).0[3], 0, "transparent elsewhere");

        // Buttons: picture (frame) and caption (glyphs), commands and spumux geometry.
        assert_eq!(spec.buttons.len(), 2);
        assert_eq!(spec.buttons[0].action, ButtonAction::Commands("g2 = 0; jump titleset 1 menu;".into()));
        assert_eq!(spec.buttons[1].action, ButtonAction::Commands("g1 = 0; jump title 1;".into()));
        assert_eq!(spec.buttons[0].rect, Rect { x0: 400, y0: 40, x1: 600, y1: 140 });
        let hl = image::open(&files.highlight).unwrap().to_rgba8();
        assert_eq!(hl.get_pixel(401, 90).0, [255, 210, 0, 204], "frame of the picture button");
        assert_eq!(hl.get_pixel(500, 90).0[3], 0, "inside of the frame stays clear");
        let text_px = (60..360).flat_map(|x| (470..520).map(move |y| (x, y))).filter(|&(x, y)| hl.get_pixel(x, y).0[3] > 0).count();
        assert!(text_px > 200, "caption glyphs in the mask: {text_px}");
        let xml = std::fs::read_to_string(&files.spumux_xml).unwrap();
        assert!(xml.contains(r#"name="b1" x0="400" y0="40" x1="600" y1="140""#), "{xml}");
        assert!(xml.contains(r#"down="b2""#) || xml.contains(r#"left="b2""#), "navigation computed: {xml}");

        // Root menu: still (no video, no sound).
        let (rspec, rfiles) = &out.pages[1];
        assert!(!rspec.motion && rfiles.motion_secs.is_none());
        assert_eq!(rspec.buttons[0].action, ButtonAction::Commands("jump vmgm menu 1;".into()));
        std::fs::remove_dir_all(&dir).ok();
    }

    fn indicator(x: f64, y: f64, target: &str) -> Element {
        Element {
            id: format!("ind_{target}"),
            content: Content::Rect { color: "#00FF00".into(), border_color: None, border_width: None },
            w: 30.0,
            h: 30.0,
            indicator_for: Some(target.into()),
            ..text(x, y, "", None)
        }
    }

    #[test]
    fn indicator_joins_the_button_masks_only() {
        let dir = std::env::temp_dir().join(format!("cx_layout_ind_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let l = layout(vec![menu(
            "main",
            MenuRole::Title,
            None,
            vec![
                indicator(20.0, 110.0, "Play"),
                text(60.0, 100.0, "Play", Some(Action::PlayTitle { title: 1 })),
                text(60.0, 300.0, "More", Some(Action::PlayAll)),
            ],
        )]);
        let out = build_custom_menus(&l, &titles(1), TvStandard::Pal, &dir, 15.0).unwrap();
        let (spec, files) = &out.pages[0];
        assert_eq!(spec.buttons.len(), 2, "the indicator is no button");
        assert_eq!(spec.buttons[0].rect, Rect { x0: 20, y0: 100, x1: 360, y1: 150 }, "button box ∪ indicator box");
        let MenuLayer::Image(under) = &files.custom.as_ref().unwrap().layers[0] else { panic!() };
        assert_eq!(image::open(under).unwrap().to_rgba8().get_pixel(35, 125).0[3], 0, "not in the background");
        for mask in [&files.highlight, &files.select] {
            assert!(image::open(mask).unwrap().to_rgba8().get_pixel(35, 125).0[3] > 0, "in {}", mask.display());
        }
        // The D-pad routing ignores the indicator (as Test Remote does).
        let nav = menu_button_navigation(&l.menus[0], l.canvas, TvStandard::Pal, false);
        let rename = |n: &Option<String>| n.as_deref().map(|n| if n == "Play" { "b1" } else { "b2" }.to_string());
        for ((_, remote), disc) in nav.iter().zip(&spec.buttons) {
            assert_eq!((rename(&remote.up), rename(&remote.down)), (disc.nav.up.clone(), disc.nav.down.clone()));
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn indicator_and_play_mode_validation() {
        let err = |l: &CustomLayout| validate(l, &titles(1), TvStandard::Pal).unwrap_err().to_string();
        let play = || text(60.0, 100.0, "Play", Some(Action::PlayTitle { title: 1 }));
        let mut with_action = indicator(20.0, 110.0, "Play");
        with_action.action = Some(Action::PlayAll);
        let mut to_self = indicator(20.0, 110.0, "x");
        to_self.id = "x".into();
        let cases = [
            (vec![play(), with_action], "cannot have an action"),
            (vec![play(), indicator(20.0, 110.0, "nope")], "unknown element 'nope'"),
            (vec![play(), to_self], "points to itself"),
            (vec![play(), text(60.0, 300.0, "Plain", None), indicator(20.0, 310.0, "Plain")], "not a button"),
            // The grown rectangle of Play would cover More.
            (vec![play(), text(400.0, 100.0, "More", Some(Action::PlayAll)), indicator(380.0, 110.0, "Play")], "indicators must not overlap"),
        ];
        for (elements, want) in cases {
            let e = err(&layout(vec![menu("m", MenuRole::Title, None, elements)]));
            assert!(e.contains(want), "{want}: {e}");
        }
        validate(&layout(vec![menu("m", MenuRole::Title, None, vec![play(), indicator(20.0, 110.0, "Play")])]), &titles(1), TvStandard::Pal).unwrap();

        let mut m = menu("m", MenuRole::Title, None, vec![]);
        (m.play_mode, m.timeout_secs) = (Some(MenuPlayMode::OnceActivate), Some(300.0));
        let e = err(&layout(vec![m]));
        assert!(e.contains("between 0 and 254") && e.contains("needs a start button"), "{e}");
    }

    #[test]
    fn play_modes_set_still_and_post() {
        let dir = std::env::temp_dir().join(format!("cx_layout_pm_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut auto = text(60.0, 300.0, "Auto", Some(Action::PlayAll));
        auto.auto_execute = true;
        let mut once = menu("a", MenuRole::Title, None, vec![text(60.0, 100.0, "Play", Some(Action::PlayTitle { title: 1 }))]);
        once.play_mode = Some(MenuPlayMode::Once);
        let mut activate = menu("b", MenuRole::Title, None, vec![auto, text(60.0, 100.0, "Play", Some(Action::PlayTitle { title: 1 }))]);
        (activate.play_mode, activate.timeout_secs) = (Some(MenuPlayMode::OnceActivate), Some(7.4));
        let looping = menu("c", MenuRole::Title, None, vec![text(60.0, 100.0, "Play", Some(Action::PlayTitle { title: 1 }))]);
        let out = build_custom_menus(&layout(vec![once, activate, looping]), &titles(1), TvStandard::Pal, &dir, 15.0).unwrap();
        let v = &out.vmgm_menus;
        assert_eq!((v[0].pause_secs, v[0].post.as_deref()), (Some(255), None), "once: infinite still");
        // The start button is the first one without auto-execute.
        assert_eq!((v[1].pause_secs, v[1].post.as_deref()), (Some(7), Some("g1 = 0; jump title 1;")));
        assert_eq!((v[2].pause_secs, v[2].post.as_deref()), (None, None), "loop: unchanged");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ntsc_scales_the_canvas() {
        let l = CustomLayout {
            canvas: Canvas { width: 720, height: 576 },
            ..layout(vec![menu("m", MenuRole::Title, None, vec![text(0.0, 288.0, "x", Some(Action::PlayTitle { title: 1 }))])])
        };
        let e = &l.menus[0].elements[0];
        assert_eq!(frame_box(e, l.canvas, TvStandard::Ntsc), (0, 240, 300, 42));
        assert_eq!(button_rect(e, l.canvas, TvStandard::Ntsc), Some(Rect { x0: 0, y0: 240, x1: 300, y1: 282 }));
        assert!((frame_font_size(36.0, l.canvas, TvStandard::Ntsc) - 30.0).abs() < 1e-4);
    }

    #[test]
    fn group_field_roundtrips_and_is_optional() {
        let json = r##"{"id":"a","type":"text","text":"x","x":0,"y":0,"w":10,"h":10,"group":"g1"}"##;
        let e: Element = serde_json::from_str(json).unwrap();
        assert_eq!(e.group.as_deref(), Some("g1"));
        let again: Element = serde_json::from_str(&serde_json::to_string(&e).unwrap()).unwrap();
        assert_eq!(again.group.as_deref(), Some("g1"));
        let plain: Element = serde_json::from_str(&json.replace(r#","group":"g1""#, "")).unwrap();
        assert_eq!(plain.group, None);
        assert!(!serde_json::to_string(&plain).unwrap().contains("group"));
    }

    fn rect(x: f64, y: f64, color: &str, border: Option<(&str, f32)>, action: Option<Action>) -> Element {
        let mut e = text(x, y, "", action);
        e.w = 100.0;
        e.h = 50.0;
        e.content = Content::Rect { color: color.into(), border_color: border.map(|b| b.0.into()), border_width: border.map(|b| b.1) };
        e
    }

    #[test]
    fn rect_content_roundtrips_and_border_is_optional() {
        let c: Content = serde_json::from_str(r##"{"type":"rect","color":"#112233"}"##).unwrap();
        assert_eq!(c, Content::Rect { color: "#112233".into(), border_color: None, border_width: None });
        let s = serde_json::to_string(&c).unwrap();
        assert!(s.contains(r#""type":"rect""#) && !s.contains("border"), "{s}");
        let c: Content = serde_json::from_str(r##"{"type":"rect","borderColor":"#fff","borderWidth":3}"##).unwrap();
        assert_eq!(c, Content::Rect { color: "#FFFFFF".into(), border_color: Some("#fff".into()), border_width: Some(3.0) });
        let s = serde_json::to_string(&c).unwrap();
        assert!(s.contains(r#""borderColor":"#) && s.contains(r#""borderWidth":3"#), "{s}");
    }

    #[test]
    fn rect_validation_rejects_bad_colours_and_width() {
        let l = layout(vec![menu("m", MenuRole::Title, None, vec![
            rect(10.0, 10.0, "red", None, None),
            rect(10.0, 100.0, "#000", Some(("nope", 2.0)), None),
            rect(10.0, 200.0, "#000", Some(("#fff", 500.0)), None),
        ])]);
        let err = validate(&l, &titles(1), TvStandard::Pal).unwrap_err().0.join("\n");
        assert!(err.contains("Rectangle colour 'red'"), "{err}");
        assert!(err.contains("Border colour 'nope'"), "{err}");
        assert!(err.contains("Border width"), "{err}");
        assert!(err.contains("Element 1 (Rectangle)"), "{err}");
    }

    #[test]
    fn rect_image_paints_fill_and_border() {
        let img = rect_image([1, 2, 3], Some(([9, 8, 7], 2)), 20, 10, 255);
        assert_eq!(img.get_pixel(10, 5).0, [1, 2, 3, 255]);
        assert_eq!(img.get_pixel(0, 0).0, [9, 8, 7, 255]);
        assert_eq!(img.get_pixel(19, 9).0, [9, 8, 7, 255]);
        assert_eq!(img.get_pixel(2, 2).0, [1, 2, 3, 255]);
        let plain = rect_image([1, 2, 3], None, 20, 10, 128);
        assert!(plain.pixels().all(|p| p.0 == [1, 2, 3, 128]));
        // Border clamps to half the smaller side and to at least 1 px.
        let c = Canvas::default();
        assert_eq!(rect_border(&Some("#fff".into()), &Some(100.0), c, TvStandard::Pal, 40, 10).map(|b| b.1), Some(5));
        assert_eq!(rect_border(&Some("#fff".into()), &Some(0.01), c, TvStandard::Pal, 40, 10).map(|b| b.1), Some(1));
        assert_eq!(rect_border(&Some("#fff".into()), &Some(0.0), c, TvStandard::Pal, 40, 10), None);
    }

    #[test]
    fn renders_a_rect_into_the_background_layer() {
        let dir = std::env::temp_dir().join(format!("cx_layout_rect_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let panel = rect(100.0, 100.0, "#112233", Some(("#FF0000", 2.0)), None);
        let button = rect(300.0, 100.0, "#445566", None, Some(Action::PlayTitle { title: 1 }));
        let l = layout(vec![menu("main", MenuRole::Title, None, vec![panel, button])]);
        validate(&l, &titles(1), TvStandard::Pal).unwrap();
        let out = build_custom_menus(&l, &titles(1), TvStandard::Pal, &dir, 15.0).unwrap();
        let (spec, files) = &out.pages[0];
        let MenuLayer::Image(under) = &files.custom.as_ref().unwrap().layers[0] else { panic!() };
        let under = image::open(under).unwrap().to_rgba8();
        assert_eq!(under.get_pixel(150, 120).0, [17, 34, 51, 255], "fill drawn");
        assert_eq!(under.get_pixel(100, 100).0, [255, 0, 0, 255], "border drawn");
        assert_eq!(under.get_pixel(350, 120).0, [68, 85, 102, 255]);
        assert_eq!(spec.buttons.len(), 1, "a Rect with an action is a button");
        let hl = image::open(&files.highlight).unwrap().to_rgba8();
        assert_eq!(hl.get_pixel(301, 120).0[3], 204, "frame highlight around the rect button");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Three stacked buttons a/b/c and a decoration d.
    fn stacked() -> CustomMenu {
        let mut deco = text(400.0, 40.0, "d", None);
        deco.w = 100.0;
        menu("main", MenuRole::Title, None, vec![
            text(60.0, 40.0, "a", Some(Action::PlayTitle { title: 1 })),
            text(60.0, 200.0, "b", Some(Action::PlayAll)),
            text(60.0, 360.0, "c", Some(Action::PlayChapter { title: 1, chapter: 2 })),
            deco,
        ])
    }

    #[test]
    fn nav_overrides_apply_after_automatic_routing() {
        let canvas = Canvas { width: 720, height: 576 };
        let mut m = stacked();
        let auto = menu_button_navigation(&m, canvas, TvStandard::Pal, false);
        assert_eq!(auto[0].1.down.as_deref(), Some("b"));
        m.elements[0].nav = Some(NavOverride {
            down: Some("c".into()),
            up: Some("missing".into()),
            left: Some("d".into()),
            right: Some("a".into()),
        });
        for bluray in [false, true] {
            let frame: MenuFrame = if bluray { MenuFrame::square(1920, 1080) } else { TvStandard::Pal.into() };
            let got = menu_button_navigation(&m, canvas, frame, bluray);
            let base = menu_button_navigation(&stacked(), canvas, frame, bluray);
            assert_eq!(got[0].1.down.as_deref(), Some("c"), "override wins");
            // Unknown, non-button and self targets fall back to the automatic route.
            assert_eq!((&got[0].1.up, &got[0].1.left, &got[0].1.right), (&base[0].1.up, &base[0].1.left, &base[0].1.right));
            assert_eq!(got[1..], base[1..]);
        }
        let err = validate(&layout(vec![m]), &titles(1), TvStandard::Pal).unwrap_err();
        let msgs = err.0.join("\n");
        assert!(msgs.contains("(Text 'a'): D-pad up points to an unknown element 'missing'"), "{msgs}");
        assert!(msgs.contains("(Text 'a'): D-pad left points to 'd', which is not a button"), "{msgs}");
        assert!(msgs.contains("(Text 'a'): D-pad right points to the button itself"), "{msgs}");
        assert!(!msgs.contains("D-pad down"), "{msgs}");
    }

    #[test]
    fn nav_and_auto_execute_json_round_trip() {
        let plain = text(0.0, 0.0, "a", Some(Action::PlayAll));
        let s = serde_json::to_string(&plain).unwrap();
        assert!(!s.contains("nav") && !s.contains("autoExecute"), "old JSON unchanged: {s}");
        let mut e = plain.clone();
        e.nav = Some(NavOverride { down: Some("c".into()), ..Default::default() });
        e.auto_execute = true;
        let s = serde_json::to_string(&e).unwrap();
        assert!(s.contains(r#""nav":{"down":"c"}"#) && s.contains(r#""autoExecute":true"#), "{s}");
        assert_eq!(serde_json::from_str::<Element>(&s).unwrap(), e);
        // The editor sends null for automatic directions.
        let mut v: serde_json::Value = serde_json::from_str(&s).unwrap();
        v["nav"] = serde_json::json!({ "up": null, "down": "c", "left": null, "right": null });
        assert_eq!(serde_json::from_value::<Element>(v).unwrap(), e);
    }

    #[test]
    fn dvd_auto_execute_reaches_spumux_and_never_starts_focused() {
        let dir = std::env::temp_dir().join(format!("cx_autoexec_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut m = stacked();
        m.elements[0].auto_execute = true;
        m.elements[2].nav = Some(NavOverride { down: Some("a".into()), ..Default::default() });
        let l = layout(vec![m]);
        validate(&l, &titles(1), TvStandard::Pal).unwrap();
        let out = build_custom_menus(&l, &titles(1), TvStandard::Pal, &dir, 15.0).unwrap();
        let (spec, files) = &out.pages[0];
        assert_eq!(spec.buttons.iter().map(|b| b.auto_action).collect::<Vec<_>>(), [true, false, false]);
        assert_eq!(spec.pre.as_deref(), Some("s8 = 2k;"), "focus starts on b2, the first button without auto-action");
        let xml = std::fs::read_to_string(&files.spumux_xml).unwrap();
        assert!(xml.contains(r#"<button name="b1" "#) && xml.lines().any(|l| l.contains(r#"name="b1""#) && l.contains(r#"autoaction="1""#)), "{xml}");
        assert_eq!(xml.matches("autoaction").count(), 1, "{xml}");
        assert!(xml.lines().any(|l| l.contains(r#"name="b3""#) && l.contains(r#"down="b1""#)), "override: {xml}");
        // spumux puts the flag where dvd_mux reads it (name, two modifier bytes, autoaction, group).
        let defs = crate::spumux::parse_xml(&xml, &dir).unwrap();
        assert!(defs[0].menu.as_ref().unwrap().buttons[0].autoaction);
        let mut mpg = Vec::new();
        crate::spumux::mux(std::io::Cursor::new(Vec::new()), &mut mpg, defs, 0).unwrap();
        // Button table (command 3, three buttons): name, 4 flag bytes, rect (8), four nav names.
        let mut i = mpg.windows(5).position(|w| w == b"\x03\x03b1\0").unwrap() + 2;
        let skip_str = |i: &mut usize| *i += mpg[*i..].iter().position(|&c| c == 0).unwrap() + 1;
        let mut flags = Vec::new();
        for _ in 0..3 {
            skip_str(&mut i);
            flags.push(mpg[i..i + 3].to_vec());
            i += 12;
            (0..4).for_each(|_| skip_str(&mut i));
        }
        assert_eq!(flags, [vec![0, 0, 1], vec![0, 0, 0], vec![0, 0, 0]]);

        // Every button auto-executing cannot work.
        let mut all = l.clone();
        all.menus[0].elements.iter_mut().for_each(|e| e.auto_execute = true);
        let err = validate(&all, &titles(1), TvStandard::Pal).unwrap_err();
        assert!(err.0.iter().any(|e| e.contains("every button runs on focus")), "{err:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn menu_button_navigation_matches_author_on_pal_and_bd1080() {
        let mut deco = text(40.0, 20.0, "Title", None);
        deco.id = "deco".into();
        deco.w = 640.0;
        deco.h = 40.0;

        // Stacked and mixed-width left/right buttons, plus one out-of-frame button that must be skipped.
        let mut top = text(100.0, 40.0, "Play", Some(Action::PlayTitle { title: 1 }));
        top.id = "btn_top".into();
        top.w = 340.0;
        top.h = 50.0;

        let mut mid_left = text(100.0, 200.0, "Chapters", Some(Action::menu("chapters")));
        mid_left.id = "btn_mid_left".into();
        mid_left.w = 140.0;
        mid_left.h = 50.0;

        let mut mid_right = text(260.0, 200.0, "Audio", Some(Action::menu("settings")));
        mid_right.id = "btn_mid_right".into();
        mid_right.w = 240.0;
        mid_right.h = 50.0;

        let mut bottom = text(100.0, 360.0, "Play All", Some(Action::PlayAll));
        bottom.id = "btn_bottom".into();
        bottom.w = 220.0;
        bottom.h = 50.0;

        let mut offscreen = text(760.0, 200.0, "Hidden", Some(Action::PlayAll));
        offscreen.id = "btn_offscreen".into();

        let m = menu("main", MenuRole::Title, None, vec![deco, top, mid_left, mid_right, bottom, offscreen]);
        let pal_canvas = Canvas { width: 720, height: 576 };

        let check = |canvas: Canvas, frame: MenuFrame, bluray: bool| {
            let got = menu_button_navigation(&m, canvas, frame, bluray);
            let mut expected: Vec<MenuButton> = m
                .elements
                .iter()
                .enumerate()
                .filter(|(_, e)| e.action.is_some())
                .filter_map(|(n, e)| {
                    let rect = if bluray {
                        bd_button_rect(e, canvas, frame)
                    } else {
                        button_rect(e, canvas, frame)
                    }?;
                    Some(MenuButton {
                        name: e.id.clone(),
                        template_index: n,
                        location: "CUSTOM".into(),
                        rect,
                        action: ButtonAction::Commands(String::new()),
                        label: None,
                        thumbnail: None,
                        clip: None,
                        nav: Navigation::default(),
                        auto_action: false,
                    })
                })
                .collect();
            author::compute_navigation(&mut expected);
            let expected_pairs: Vec<(String, Navigation)> = expected.into_iter().map(|b| (b.name, b.nav)).collect();
            assert_eq!(got, expected_pairs);
            got
        };

        let pal_nav = check(pal_canvas, TvStandard::Pal.into(), false);
        assert_eq!(pal_nav.len(), 4);
        assert_eq!(pal_nav[0].0, "btn_top");
        assert_eq!(pal_nav[0].1.down.as_deref(), Some("btn_mid_left"));
        assert_eq!(pal_nav[1].0, "btn_mid_left");
        assert_eq!(pal_nav[1].1.up.as_deref(), Some("btn_top"));
        assert_eq!(pal_nav[1].1.right.as_deref(), Some("btn_mid_right"));
        assert_eq!(pal_nav[1].1.down.as_deref(), Some("btn_bottom"));
        assert_eq!(pal_nav[2].0, "btn_mid_right");
        assert_eq!(pal_nav[2].1.up.as_deref(), Some("btn_top"));
        assert_eq!(pal_nav[2].1.left.as_deref(), Some("btn_mid_left"));
        assert_eq!(pal_nav[2].1.down.as_deref(), Some("btn_bottom"));
        assert_eq!(pal_nav[3].0, "btn_bottom");
        assert_eq!(pal_nav[3].1.up.as_deref(), Some("btn_mid_left"));

        // BD1080 with scaled canvas (all 5 action elements fit after checking 720x576 canvas vs offscreen x=900 -> >720).
        let bd_nav = check(pal_canvas, MenuFrame::square(1920, 1080), true);
        assert_eq!(bd_nav.len(), 4);
        assert_eq!(bd_nav[1].1.right.as_deref(), Some("btn_mid_right"));
        assert_eq!(bd_nav[2].1.left.as_deref(), Some("btn_mid_left"));

        // BD1080 native 1920x1080 canvas includes the button at x=760.
        let bd_native_canvas = Canvas { width: 1920, height: 1080 };
        let bd_native = check(bd_native_canvas, MenuFrame::square(1920, 1080), true);
        assert_eq!(bd_native.len(), 5);
        assert_eq!(bd_native[4].0, "btn_offscreen");
        assert_eq!(bd_native[2].1.right.as_deref(), Some("btn_offscreen"));
        assert_eq!(bd_native[4].1.left.as_deref(), Some("btn_mid_right"));
    }

    #[test]
    fn arbitrary_angle_rotation_json_and_normalization() {
        let int_el: Element = serde_json::from_str(
            r#"{"id":"a","type":"text","text":"Hi","x":10,"y":10,"w":100,"h":40,"rotation":90}"#,
        )
        .unwrap();
        assert_eq!(int_el.rotation, 90.0);

        let frac_el: Element = serde_json::from_str(
            r#"{"id":"b","type":"text","text":"Hi","x":10,"y":10,"w":100,"h":40,"rotation":37.5}"#,
        )
        .unwrap();
        assert_eq!(frac_el.rotation, 37.5);

        assert_eq!(normalize_angle(-45.0), 315.0);
        assert_eq!(normalize_angle(360.0), 0.0);
        assert_eq!(normalize_angle(725.5), 5.5);
        assert!(is_unrotated(0.0) && is_unrotated(360.0) && !is_unrotated(0.5));

        let mut nan_el = text(100.0, 100.0, "NaN", None);
        nan_el.rotation = f64::NAN;
        let err = validate(&layout(vec![menu("m", MenuRole::Title, None, vec![nan_el])]), &titles(1), TvStandard::Pal).unwrap_err();
        assert!(err.0.iter().any(|e| e.contains("finite")), "{err:?}");
    }

    #[test]
    fn rotated_text_and_rect_buttons_validate_aabb_and_render() {
        let ts = titles(1);
        let canvas = Canvas::default();
        // 45° rotated text button inside canvas, plus a 30° rotated rect button.
        let mut tbtn = text(100.0, 120.0, "Play Film", Some(Action::PlayTitle { title: 1 }));
        tbtn.w = 180.0;
        tbtn.h = 44.0;
        tbtn.rotation = 45.0;

        let mut rbtn = rect(400.0, 260.0, "#336699", Some(("#FFFFFF", 2.0)), Some(Action::PlayAll));
        rbtn.w = 140.0;
        rbtn.h = 60.0;
        rbtn.rotation = 30.0;

        let l = layout(vec![menu("m", MenuRole::Title, None, vec![tbtn.clone(), rbtn.clone()])]);
        validate(&l, &ts, TvStandard::Pal).unwrap();

        // button_rect uses rotated AABB with even y bounds.
        let trect = button_rect(&tbtn, canvas, TvStandard::Pal).unwrap();
        assert!(trect.y0 % 2 == 0 && trect.y1 % 2 == 0);
        assert!(trect.y0 < 120 && trect.y1 > 164, "rotated height expands past unrotated 120..164: {trect:?}");

        // Two buttons whose unrotated boxes do NOT overlap, but whose 45° rotated AABBs DO overlap.
        let mut b1 = text(200.0, 200.0, "One", Some(Action::PlayTitle { title: 1 }));
        b1.w = 200.0;
        b1.h = 40.0;
        b1.rotation = 45.0;
        let mut b2 = text(200.0, 270.0, "Two", Some(Action::PlayAll));
        b2.w = 200.0;
        b2.h = 40.0;
        b2.rotation = 45.0;
        let overlap_err = validate(&layout(vec![menu("m", MenuRole::Title, None, vec![b1, b2])]), &ts, TvStandard::Pal)
            .unwrap_err()
            .0
            .join("\n");
        assert!(overlap_err.contains("overlaps"), "{overlap_err}");

        // Element whose unrotated box fits inside 720x576, but 45° rotation pushes a corner outside.
        let mut edge = text(600.0, 200.0, "Edge", None);
        edge.w = 110.0;
        edge.h = 110.0;
        edge.rotation = 45.0;
        let edge_err = validate(&layout(vec![menu("m", MenuRole::Title, None, vec![edge])]), &ts, TvStandard::Pal)
            .unwrap_err()
            .0
            .join("\n");
        assert!(edge_err.contains("outside"), "{edge_err}");

        // element_text_lines keeps unrotated (w, h) wrapping even at 90°.
        let mut wrapped = text(50.0, 50.0, "WordOne WordTwo WordThree WordFour", None);
        wrapped.w = 180.0;
        wrapped.h = 200.0;
        if let Content::Text { wrap, .. } = &mut wrapped.content {
            *wrap = true;
        }
        let lines_0 = element_text_lines(&wrapped, canvas, TvStandard::Pal).unwrap();
        wrapped.rotation = 90.0;
        let lines_90 = element_text_lines(&wrapped, canvas, TvStandard::Pal).unwrap();
        assert_eq!(lines_0, lines_90);

        // Rendering: rotated glyphs appear in both the background layer and highlight/select masks.
        let dir = std::env::temp_dir().join(format!("cx_layout_rot_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let out = build_custom_menus(&l, &ts, TvStandard::Pal, &dir, 10.0).unwrap();
        let (spec, files) = &out.pages[0];
        assert_eq!(spec.buttons.len(), 2);
        let hl = image::open(&files.highlight).unwrap().to_rgba8();
        let sel = image::open(&files.select).unwrap().to_rgba8();
        let lit_top = (trect.x0..trect.x1).flat_map(|x| (trect.y0..120).map(move |y| (x, y))).filter(|&(x, y)| hl.get_pixel(x, y).0[3] > 0).count();
        let lit_bot = (trect.x0..trect.x1).flat_map(|x| (164..trect.y1).map(move |y| (x, y))).filter(|&(x, y)| hl.get_pixel(x, y).0[3] > 0).count();
        assert!(lit_top > 0 && lit_bot > 0, "rotated text glyphs extend above and below unrotated box: top={lit_top}, bot={lit_bot}");
        assert!(sel.pixels().any(|p| p.0[3] > 0));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn non_square_pixel_aspect_rotation_and_zero_fast_path() {
        let pal_pa = TvStandard::Pal.menu_pixel_aspect();
        // A 120x12 bar rotated 45° on PAL should have equal physical display width and height:
        // aabb_w * pal_pa == aabb_h.
        let (_, _, aw, ah) = rotated_aabb(100.0, 100.0, 120.0, 12.0, 45.0, pal_pa);
        assert!((aw * pal_pa - ah).abs() < 1e-6, "aw={aw}, ah={ah}, pa={pal_pa}");

        // Rasterized 120x4 horizontal stripe rotated 45° on PAL: lit pixels lie along dy / (dx * pal_pa) == 1.0.
        let src = RgbaImage::from_pixel(120, 4, image::Rgba([255, 255, 255, 255]));
        let (rot, rx, ry) = rotate_rgba(src.clone(), 45.0, pal_pa, (100, 100));
        let (cx, cy) = (100.0 + 60.0, 100.0 + 2.0);
        let max_err = rot
            .enumerate_pixels()
            .filter(|(_, _, p)| p.0[3] >= 200)
            .map(|(qx, qy, _)| {
                let dx_disp = (rx as f64 + qx as f64 + 0.5 - cx) * pal_pa;
                let dy_disp = ry as f64 + qy as f64 + 0.5 - cy;
                (dy_disp - dx_disp).abs()
            })
            .fold(0.0f64, f64::max);
        assert!(max_err < 3.5, "45° stripe on PAL should stay aligned in display space: max_err={max_err}");

        // 0° fast path returns byte-identical pixels and exact origin.
        let (fast, fx, fy) = rotate_rgba(src.clone(), 0.0, pal_pa, (42, 84));
        assert_eq!((fx, fy), (42, 84));
        assert_eq!(fast.as_raw(), src.as_raw());
    }

    fn styled_text() -> Content {
        Content::Text {
            text: "Hi".into(),
            font: "Arial".into(),
            size: 40.0,
            color: "#FF0000".into(),
            align: "center".into(),
            bold: true,
            italic: false,
            shadow: false,
            wrap: false,
            bg_color: None,
            bg_opacity: None,
            rx: None,
            ry: None,
            padding: None,
            shadow_color: None,
            shadow_opacity: None,
            shadow_x: None,
            shadow_y: None,
            shadow_blur: None,
            outline_color: None,
            outline_width: None,
        }
    }

    fn draw(c: &Content) -> (RgbaImage, menu::Coverage) {
        draw_text_element(c, 200, 80, Canvas::default(), TvStandard::Pal)
    }

    fn cov_bounds(c: &menu::Coverage) -> (u32, u32, u32, u32) {
        let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0, 0);
        for y in 0..c.height {
            for x in 0..c.width {
                if c.data[(y * c.width + x) as usize] > 0.0 {
                    (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
                }
            }
        }
        (x0, y0, x1, y1)
    }

    #[test]
    fn default_text_matches_the_old_render_path() {
        for shadow in [false, true] {
            let mut c = styled_text();
            if let Content::Text { shadow: sh, .. } = &mut c {
                *sh = shadow;
            }
            let (img, cov) = draw(&c);
            let mut old = RgbaImage::new(200, 80);
            let old_cov = menu::text_coverage(
                "Hi",
                &menu::TextBox { family: "Arial", size_px: 40.0, bold: true, italic: false, wrap: false, align: "center", width: 200, height: 80 },
            );
            if shadow {
                menu::blend_coverage(&mut old, &old_cov, [0, 0, 0, 170], 2, 2, 255);
            }
            menu::blend_coverage(&mut old, &old_cov, [255, 0, 0, 255], 0, 0, 255);
            assert_eq!(img.as_raw(), old.as_raw(), "shadow={shadow}");
            assert_eq!(cov.data, old_cov.data);
        }
    }

    #[test]
    fn default_shadow_offset_scales_like_an_explicit_one() {
        let mut c = styled_text();
        if let Content::Text { shadow, .. } = &mut c {
            *shadow = true;
        }
        let mut explicit = c.clone();
        if let Content::Text { shadow_x, shadow_y, .. } = &mut explicit {
            (*shadow_x, *shadow_y) = (Some(2.0), Some(2.0));
        }
        // 576-line canvas on a 1080-line frame: both offsets become 4 frame pixels.
        let bd = MenuFrame::square(1920, 1080);
        let (a, _) = draw_text_element(&c, 200, 80, Canvas::default(), bd);
        let (b, _) = draw_text_element(&explicit, 200, 80, Canvas::default(), bd);
        assert_eq!(a.as_raw(), b.as_raw());
    }

    #[test]
    fn text_box_fill_has_rounded_transparent_corners() {
        let mut c = styled_text();
        if let Content::Text { bg_color, bg_opacity, rx, ry, .. } = &mut c {
            (*bg_color, *bg_opacity, *rx, *ry) = (Some("#00FF00".into()), Some(0.5), Some(20.0), Some(20.0));
        }
        let (img, _) = draw(&c);
        assert_eq!(img.get_pixel(0, 0)[3], 0);
        assert_eq!(img.get_pixel(199, 79)[3], 0);
        assert_eq!(*img.get_pixel(100, 5), image::Rgba([0, 255, 0, 128]));
        assert_eq!(*img.get_pixel(100, 40), *img.get_pixel(100, 5)); // not under a glyph pixel
    }

    #[test]
    fn padding_shifts_the_glyph_coverage() {
        let (_, plain) = draw(&styled_text());
        let mut c = styled_text();
        if let Content::Text { padding, align, .. } = &mut c {
            (*padding, *align) = (Some(30.0), "left".into());
        }
        let (_, padded) = draw(&c);
        let (px0, ..) = cov_bounds(&padded);
        assert!(px0 >= 30, "left-aligned padded text starts inside the padding: {px0}");
        let (x0, y0, x1, y1) = cov_bounds(&plain);
        let (qx0, qy0, qx1, qy1) = cov_bounds(&padded);
        assert!(qx1 - qx0 <= x1 - x0 + 1 && qy1 - qy0 <= y1 - y0 + 1);
        assert!(qy0 >= 30 && qy1 < 50, "text area is the box inset by the padding");
    }

    #[test]
    fn shadow_colour_offset_and_blur_change_pixels() {
        let mut c = styled_text();
        if let Content::Text { shadow, shadow_color, shadow_x, shadow_y, .. } = &mut c {
            (*shadow, *shadow_color, *shadow_x, *shadow_y) = (true, Some("#0000FF".into()), Some(6.0), Some(6.0));
        }
        let (img, cov) = draw(&c);
        // A pixel covered only by the shifted shadow is blue.
        let p = (0..80u32)
            .flat_map(|y| (0..200u32).map(move |x| (x, y)))
            .find(|&(x, y)| cov.at(x as i64, y as i64) == 0.0 && cov.at(x as i64 - 6, y as i64 - 6) > 0.9)
            .expect("shadow-only pixel");
        assert_eq!(*img.get_pixel(p.0, p.1), image::Rgba([0, 0, 255, 170]));
        if let Content::Text { shadow_blur, .. } = &mut c {
            *shadow_blur = Some(4.0);
        }
        let (blurred, _) = draw(&c);
        assert_ne!(blurred.as_raw(), img.as_raw());
        // Blur spreads the shadow beyond its sharp footprint.
        let outside = (0..80u32).flat_map(|y| (0..200u32).map(move |x| (x, y)))
            .filter(|&(x, y)| img.get_pixel(x, y)[3] == 0 && blurred.get_pixel(x, y)[3] > 0)
            .count();
        assert!(outside > 0);
    }

    #[test]
    fn outline_adds_a_ring_outside_the_glyphs() {
        let (plain, cov) = draw(&styled_text());
        let mut c = styled_text();
        if let Content::Text { outline_color, outline_width, .. } = &mut c {
            (*outline_color, *outline_width) = (Some("#0000FF".into()), Some(3.0));
        }
        let (img, cov2) = draw(&c);
        assert_eq!(cov.data, cov2.data, "highlight mask stays the glyphs");
        let ring = (0..80u32).flat_map(|y| (0..200u32).map(move |x| (x, y)))
            .filter(|&(x, y)| cov.at(x as i64, y as i64) == 0.0 && plain.get_pixel(x, y)[3] == 0 && *img.get_pixel(x, y) == image::Rgba([0, 0, 255, 255]))
            .count();
        assert!(ring > 20, "{ring}");
    }

    #[test]
    fn text_style_json_roundtrip_and_validation() {
        let old = r##"{"type":"text","text":"A"}"##;
        let c: Content = serde_json::from_str(old).unwrap();
        let out = serde_json::to_string(&c).unwrap();
        assert!(!out.contains("bgColor") && !out.contains("shadowX") && !out.contains("outline"), "{out}");
        let styled: Content = serde_json::from_str(r##"{"type":"text","text":"A","bgColor":"#112233","bgOpacity":0.5,"rx":4,"padding":2,"shadowBlur":3,"outlineWidth":1.5}"##).unwrap();
        assert!(matches!(&styled, Content::Text { bg_opacity: Some(o), padding: Some(p), .. } if *o == 0.5 && *p == 2.0));
        let mut bad = layout(vec![menu("m", MenuRole::Title, None, vec![Element { content: styled_text(), ..text(10.0, 10.0, "A", None) }])]);
        validate(&bad, &titles(1), TvStandard::Pal).unwrap();
        if let Content::Text { bg_opacity, outline_color, rx, .. } = &mut bad.menus[0].elements[0].content {
            (*bg_opacity, *outline_color, *rx) = (Some(2.0), Some("nope".into()), Some(500.0));
        }
        let err = validate(&bad, &titles(1), TvStandard::Pal).unwrap_err().to_string();
        assert!(err.contains("opacity") && err.contains("Outline colour") && err.contains("0 and 100"), "{err}");
    }

    #[test]
    fn wide_frame_squeezes_text_by_its_pixel_aspect() {
        let c = styled_text();
        let wide = TvStandard::Pal.menu_frame("16:9");
        assert!(wide.is_wide() && !MenuFrame::from(TvStandard::Pal).is_wide());
        assert_eq!(TvStandard::Ntsc.menu_frame("4:3"), MenuFrame::from(TvStandard::Ntsc), "4:3 frame unchanged");
        let (_, narrow) = draw(&c);
        let (img, cov) = draw_text_element(&c, 200, 80, Canvas::default(), wide);
        assert_eq!((img.width(), cov.width), (200, 200));
        let (a, b) = (cov_bounds(&narrow), cov_bounds(&cov));
        if a.2 == 0 {
            eprintln!("skipping: no Arial");
            return;
        }
        // Square-pixel glyphs on the 4:3 frame, 1 / (16/9 * 576/720) as wide on the 16:9 one.
        let ratio = (b.2 - b.0 + 1) as f64 / (a.2 - a.0 + 1) as f64;
        assert!((ratio - 1.0 / wide.pixel_aspect).abs() < 0.06, "ratio {ratio}");
        assert!(((b.0 + b.2) as i64 - (a.0 + a.2) as i64).abs() <= 2, "stays centred");
        assert_eq!((a.1, a.3), (b.1, b.3), "rows unchanged");
    }

    #[test]
    fn wide_layout_renders_anamorphic_with_a_letterbox_highlight() {
        let dir = std::env::temp_dir().join(format!("cx_layout_wide_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut l = layout(vec![menu("main", MenuRole::Title, None, vec![text(100.0, 100.0, "Play", Some(Action::PlayTitle { title: 1 }))])]);
        l.aspect = Some("16:9".into());
        assert_eq!(l.menu_aspect(), "16:9");
        let out = build_custom_menus(&l, &titles(1), TvStandard::Pal, &dir, 10.0).unwrap();
        let (spec, files) = &out.pages[0];
        assert_eq!(files.frame, TvStandard::Pal.menu_frame("16:9"));
        // The canvas is the 720-pixel frame: the button keeps its pixels, only its content is squeezed.
        assert_eq!(spec.buttons[0].rect, Rect { x0: 100, y0: 100, x1: 400, y1: 150 });
        let xml = std::fs::read_to_string(files.letterbox_xml.as_ref().expect("letterbox stream")).unwrap();
        // Letterbox rows: 72 + 3/4 y, kept even.
        assert!(xml.contains(r#"x0="100" y0="146" x1="400" y1="186""#), "{xml}");
        assert!(xml.contains("cm01_lb_hl.png") && xml.contains("cm01_lb_sel.png"), "{xml}");
        let hl = image::open(dir.join("cm01_hl.png")).unwrap().to_rgba8();
        let lb = image::open(dir.join("cm01_lb_hl.png")).unwrap().to_rgba8();
        let rows = |img: &RgbaImage| (0..img.height()).filter(|&y| (0..img.width()).any(|x| img.get_pixel(x, y)[3] > 0)).collect::<Vec<_>>();
        let (full, boxed) = (rows(&hl), rows(&lb));
        if !full.is_empty() {
            assert!(boxed.iter().all(|&y| (146..186).contains(&y)), "{boxed:?}");
            assert!(boxed.len() < full.len());
        }

        let mut four = l.clone();
        four.aspect = None;
        let out = build_custom_menus(&four, &titles(1), TvStandard::Pal, &dir, 10.0).unwrap();
        assert!(out.pages[0].1.letterbox_xml.is_none());
        assert_eq!(out.pages[0].1.frame, MenuFrame::from(TvStandard::Pal));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wide_menus_allow_18_buttons() {
        let buttons = (0..19).map(|i| {
            let mut e = text(10.0 + (i % 2) as f64 * 360.0, 10.0 + (i / 2) as f64 * 56.0, &format!("b{i}"), Some(Action::PlayTitle { title: 1 }));
            e.w = 340.0;
            e
        });
        let mut l = layout(vec![menu("main", MenuRole::Title, None, buttons.collect())]);
        assert!(validate(&l, &titles(1), TvStandard::Pal).is_ok());
        l.aspect = Some("16:9".into());
        let err = validate(&l, &titles(1), TvStandard::Pal).unwrap_err().to_string();
        assert!(err.contains("at most 18"), "{err}");
    }
}
