//! Blu-ray menus from a [`CustomLayout`]: the HDMV navigation (movie objects) and the rendering of
//! every menu into a background clip description plus an Interactive Graphics stream.
//!
//! Disc structure: playlist `i` / clip `i` for menu `i` (layout order), then one playlist per
//! title. Movie objects: 0 First Play, 1 Top Menu, `2 + i` menu `i`, then one per title, then (only
//! if a page has an intro) the dispatcher.
//! Registers: `GPR1` chapter mark the next title object starts at, `GPR2` play-all flag,
//! `GPR6` scratch; with intros also `GPR3` entry (0 fresh, 1 paged: skip the intro), `GPR4`/`GPR5`
//! kind and index of the dispatcher's target, `GPR7` current page (hook for outros).
//! Only HDMV (no BD-J). Every title clip of a Blu-ray menu disc also carries a pop-up IG menu
//! ([`popup_menu`]): chapters (LinkMK) and audio / subtitle tracks (SetStream, `GPR6` as scratch).

use std::path::{Path, PathBuf};

use image::{imageops, RgbaImage};

use crate::author::{self, AfterPlayback, ButtonAction, ClipSource, MenuButton, MenuFrame, Navigation, PlaybackOptions, Rect};
use crate::bd::BdRate;
use crate::encoder::{CustomMenuMedia, MenuBackground, MenuLayer};
use crate::hdmv::{self, Cmp, MovieObject, Op};
use crate::igs::{self, Command, IgButton, IgMenu, IgObject};
use crate::layout::{
    apply_nav_overrides, bd_button_rect, button_colors, clip_of, draw_text_element, element_name, fit_image, crop_normalized, icon_coverage, frame_box, is_unrotated,
    parse_color, rect_border, rect_image, rotate_coverage, rotate_rgba, video_clip, video_rotation_deg, Action,
    overlaps, Canvas, Content, CustomLayout, CustomMenu, ElementKey, LayoutError, LayoutTitle, MenuPlayMode, MenuRole, MenuSound,
};
use crate::menu;
use crate::menu_anim::{self, Intro, Pixels, Sprite};

const MARK: u32 = 1;
const FLAG: u32 = 2;
const ENTRY: u32 = 3;
const NEXT_KIND: u32 = 4;
const NEXT_INDEX: u32 = 5;
const TMP: u32 = 6;
const PAGE: u32 = 7;
/// Menu object a title's end returns to through the Top Menu title (0 = the first title menu):
/// movie titles may not use JumpObject, so they leave with JumpTitle 0 and Top Menu dispatches.
const RETURN_MENU: u32 = 8;

/// Audio / subtitle choice of a settings menu for entry `t`, applied by the title's objects right
/// before PlayPL: a SetStream in the menu is ignored by the PS4, whose check runs against the menu
/// playlist (one audio stream, no PG). 0 = no choice, else the stream number; subtitle "off" is
/// `SUB_OFF`.
fn audio_reg(t: u32) -> u32 {
    16 + 2 * (t - 1)
}
fn sub_reg(t: u32) -> u32 {
    audio_reg(t) + 1
}
const SUB_OFF: u32 = 0xFFFF;
/// Disc-wide audio / subtitle choice ([`Action::SetGlobalAudio`] / [`Action::SetGlobalSubtitle`]),
/// same values as the per-entry registers (the track number is the stream number). Far above the
/// per-entry range (`GPR16 + 2 * MAX_TITLES`) and within the 12-bit register field of a
/// register-form SetStream. Title objects apply it after the entry's own choice; an entry's own
/// button clears it, so the last choice wins.
const GLOBAL_AUDIO: u32 = 4000;
const GLOBAL_SUB: u32 = 4001;

/// Commands that apply the stored audio / subtitle choice of entry `t` (start of a title object).
fn apply_stream_choice(t: u32, audio: bool, sub: bool) -> Vec<Command> {
    let mut c = Vec::new();
    apply_streams(&mut c, audio.then_some((audio_reg(t), None)), sub.then_some((sub_reg(t), None)));
    c
}

/// Appends the commands applying the choice in the `(register, guard)` pairs; `guard` = the
/// title's track count, beyond which a stored number is skipped (SetStream for a stream the
/// playlist lacks is an error on the PS4). Goto targets are positions in `c`.
fn apply_streams(c: &mut Vec<Command>, audio: Option<(u32, Option<u32>)>, sub: Option<(u32, Option<u32>)>) {
    let guard = |reg: u32, max: Option<u32>, end: u32| {
        max.map(|n| [hdmv::compare(Op::Gpr(reg), Cmp::Gt, Op::Imm(n)), hdmv::goto(end)]).into_iter().flatten()
    };
    if let Some((reg, max)) = audio {
        let end = c.len() as u32 + 8 + 2 * max.is_some() as u32;
        // SetStream always writes the PG display flag (PSR2 bit 31, libbluray `_set_stream`):
        // keep the player's current state.
        let a = Some(reg);
        c.extend([hdmv::compare(Op::Gpr(reg), Cmp::Eq, Op::Imm(0)), hdmv::goto(end)]);
        c.extend(guard(reg, max, end));
        c.extend([
            hdmv::mov(TMP, Op::Psr(2)),
            hdmv::and(TMP, Op::Imm(0x8000_0000)),
            hdmv::compare(Op::Gpr(TMP), Cmp::Ne, Op::Imm(0)),
            hdmv::set_stream_regs(a, None, true),
            hdmv::compare(Op::Gpr(TMP), Cmp::Eq, Op::Imm(0)),
            hdmv::set_stream_regs(a, None, false),
        ]);
    }
    if let Some((reg, max)) = sub {
        let end = c.len() as u32 + 6 + 2 * max.is_some() as u32;
        c.extend([
            hdmv::compare(Op::Gpr(reg), Cmp::Eq, Op::Imm(SUB_OFF)),
            hdmv::set_stream(0),
            hdmv::compare(Op::Gpr(reg), Cmp::Eq, Op::Imm(0)),
            hdmv::goto(end),
        ]);
        // SUB_OFF is above every guard, so "off" (already applied) skips the rest too.
        c.extend(guard(reg, max, end));
        c.extend([hdmv::compare(Op::Gpr(reg), Cmp::Ne, Op::Imm(SUB_OFF)), hdmv::set_stream_regs(None, Some(reg), true)]);
    }
}

/// Targets of the dispatcher (`GPR4`).
const KIND_TITLE: u32 = 1;
const KIND_MENU: u32 = 2;
const KIND_PAGED: u32 = 3;

/// Menu clips of a still menu last this long (the playlist item then waits forever).
pub const STILL_SECS: f64 = 1.0;
/// Decoded IG objects must fit the 16 MiB object buffer.
const IG_OBJECT_BUDGET: u64 = 16 * 1024 * 1024;
/// Largest IG display set (`.sup` bytes) of a page with an intro. tsMuxeR has the set complete
/// 333 ms before the frame at the loop mark is shown (measured in `tests/menu_intro.rs`); 256 KiB
/// takes 131 ms at the 16 Mbit/s IG transport rate, so the buttons are there on that frame.
/// Real templates stay below 81 KB.
pub const IG_BUDGET: usize = 256 * 1024;

/// Properties of a menu the navigation depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuTraits {
    pub moving: bool,
    pub has_buttons: bool,
    /// The page opens with an intro animation (and is `moving`).
    pub intro: bool,
    /// [`MenuPlayMode::OnceActivate`]: element index of the start button (the first button that is
    /// not auto-execute, = IG button 1) whose commands run when the clip ends.
    pub activate: Option<usize>,
}

/// Menu id without its page suffix (`chap-1-p2` → `chap-1`): pages of one menu share it.
fn page_family(id: &str) -> &str {
    match id.rsplit_once("-p") {
        Some((head, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => id,
    }
}

/// Whether `menu` plays an intro: the layout allows animations and an element has keys.
pub fn has_intro(layout: &CustomLayout, menu: &CustomMenu) -> bool {
    layout.animations && menu.intro_secs.is_some_and(|s| s > 0.0) && menu.elements.iter().any(|e| !e.intro.is_empty())
}

/// Sound of a menu: the clip to use and a warning if a requested title has no audio.
fn menu_audio(menu: &CustomMenu, titles: &[LayoutTitle]) -> (Option<ClipSource>, Option<String>) {
    match &menu.audio {
        MenuSound::None => (None, None),
        MenuSound::File { path } => (Some(ClipSource { path: path.into(), start_secs: 0.0, has_audio: true }), None),
        MenuSound::Title { title, start_secs } => {
            let clip = clip_of(titles, *title, *start_secs);
            if clip.has_audio {
                (Some(clip), None)
            } else {
                (None, Some(format!("Title {title} has no audio – the menu stays silent")))
            }
        }
    }
}

pub fn traits(layout: &CustomLayout, titles: &[LayoutTitle], frame: MenuFrame) -> Vec<MenuTraits> {
    layout
        .menus
        .iter()
        .map(|m| {
            let intro = has_intro(layout, m);
            let moving = intro
                || m.background.video.is_some()
                || m.elements.iter().any(|e| matches!(e.content, Content::Video { .. }))
                || menu_audio(m, titles).0.is_some();
            let is_button = |e: &crate::layout::Element| e.action.is_some() && bd_button_rect(e, layout.canvas, frame).is_some();
            let has_buttons = m.elements.iter().any(is_button);
            let activate = (m.play_mode == Some(MenuPlayMode::OnceActivate))
                .then(|| m.elements.iter().position(|e| is_button(e) && !e.auto_execute))
                .flatten();
            MenuTraits { moving, has_buttons, intro, activate }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Navigation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct BdNav {
    pub objects: Vec<MovieObject>,
    /// Movie object of title `n` (index titles).
    pub title_objects: Vec<u16>,
    /// Per menu, per element: the commands of a button (`None` for plain elements).
    pub commands: Vec<Vec<Option<Vec<Command>>>>,
}

pub const FIRST_PLAY_OBJECT: u16 = 0;
pub const TOP_MENU_OBJECT: u16 = 1;

/// Playlist (= clip) number of title `t` (1-based) on a disc with `menus` menus.
pub fn title_playlist(menus: usize, t: u32) -> u32 {
    menus as u32 + t - 1
}

/// Plans the movie objects. `layout` must have passed [`crate::layout::validate_bd`].
///
/// `titles` are the layout titles (one per menu entry); `groups` lists, per entry, the chapter
/// count of each merged file. Every file is an HDMV title of its own (title numbers run over all
/// files); a file that is not the last of its entry jumps on to the next one when it ends.
pub fn plan(layout: &CustomLayout, titles: &[LayoutTitle], traits: &[MenuTraits], opts: PlaybackOptions, groups: &[Vec<usize>]) -> BdNav {
    plan_with_after(layout, titles, traits, opts, groups, &[])
}

/// [`plan`] with an end action per entry (missing = [`AfterPlayback::Default`]).
pub fn plan_with_after(
    layout: &CustomLayout,
    titles: &[LayoutTitle],
    traits: &[MenuTraits],
    opts: PlaybackOptions,
    groups: &[Vec<usize>],
    after: &[AfterPlayback],
) -> BdNav {
    let m_count = layout.menus.len();
    let t_count: usize = groups.iter().map(Vec::len).sum();
    // With intros every button that leaves a menu goes through the dispatcher object (last), which
    // tells the next menu whether to play its intro.
    let intro = traits.iter().any(|t| t.intro);
    let dispatch_obj = (2 + m_count + t_count) as u32;
    // HDMV title number of the first file of each entry (index = entry number - 1).
    let first_of: Vec<u32> = groups
        .iter()
        .scan(1u32, |next, g| {
            let first = *next;
            *next += g.len() as u32;
            Some(first)
        })
        .collect();
    let first_file = |entry: u32| first_of.get(entry as usize - 1).copied().unwrap_or(1);
    let menu_obj = |i: usize| 2 + i as u32;
    let title_obj = |t: usize| (2 + m_count + t - 1) as u32;
    let first_title_menu = layout.menus.iter().position(|m| m.role == MenuRole::Title).unwrap_or(0);
    let by_id = |id: &str| layout.menus.iter().position(|m| m.id == id).unwrap_or(first_title_menu);
    // Where a title's playback returns to: the first title menu that plays it, else the first.
    let main_menu = |t: u32| -> usize {
        layout
            .menus
            .iter()
            .position(|m| {
                m.role == MenuRole::Title
                    && m.elements.iter().any(|e| {
                        matches!(e.action, Some(Action::PlayTitle { title }) | Some(Action::PlayChapter { title, .. }) if title == t)
                    })
            })
            .unwrap_or(first_title_menu)
    };
    // The title's own menu (root menus before settings menus), if any.
    let own_menu = |t: u32| -> Option<usize> {
        [MenuRole::Root, MenuRole::Settings]
            .iter()
            .find_map(|&r| layout.menus.iter().position(|m| m.role == r && m.title == Some(t)))
    };

    // Titles are entered with JumpTitle (not JumpObject): libbluray only switches its current title on
    // that, and VLC hides the time display while the current title is an interactive one (menu/FP).
    let via_dispatcher = |kind: u32, index: u32| {
        vec![hdmv::mov(NEXT_KIND, Op::Imm(kind)), hdmv::mov(NEXT_INDEX, Op::Imm(index)), hdmv::jump_object(dispatch_obj)]
    };
    let to_title = |n: u32| if intro { via_dispatcher(KIND_TITLE, n) } else { vec![hdmv::jump_title(n)] };
    let go = |jump: Vec<Command>, mark: u32, flag: u32| [vec![hdmv::mov(MARK, Op::Imm(mark)), hdmv::mov(FLAG, Op::Imm(flag))], jump].concat();

    let global = |audio: bool| {
        layout.menus.iter().flat_map(|m| &m.elements).any(|e| match e.action {
            Some(Action::SetGlobalAudio { .. }) => audio,
            Some(Action::SetGlobalSubtitle { .. }) => !audio,
            _ => false,
        })
    };
    let (global_audio, global_sub) = (global(true), global(false));
    // An entry's own choice cancels the disc-wide one (see GLOBAL_AUDIO).
    let clear = |on: bool, reg: u32| on.then(|| hdmv::mov(reg, Op::Imm(0)));

    let mut commands = Vec::new();
    for m in &layout.menus {
        let mut per = Vec::new();
        for e in &m.elements {
            let Some(action) = &e.action else {
                per.push(None);
                continue;
            };
            let cmds = match action {
                Action::PlayAll => go(to_title(1), 0, 1),
                Action::PlayTitle { title } => go(to_title(first_file(*title)), 0, 0),
                Action::PlayChapter { title, chapter } => {
                    // Chapters run across the merged files: find the file and its local mark.
                    let mut local = chapter - 1;
                    let mut file = 0;
                    for (k, &n) in groups.get(*title as usize - 1).into_iter().flatten().enumerate() {
                        if local < n as u32 {
                            file = k;
                            break;
                        }
                        local -= n as u32;
                    }
                    go(to_title(first_file(*title) + file as u32), local, 0)
                }
                Action::Menu { menu, .. } if intro => {
                    let target = by_id(menu);
                    // Next / previous page of the same menu: no intro again. Role and title are not enough: a
                    // title's root and chapter menus share both but are different menus.
                    let (to, from) = (&layout.menus[target], m);
                    let paged = to.role == from.role && to.title == from.title && page_family(&to.id) == page_family(&from.id);
                    via_dispatcher(if paged { KIND_PAGED } else { KIND_MENU }, menu_obj(target))
                }
                Action::Menu { menu, .. } => vec![hdmv::jump_object(menu_obj(by_id(menu)))],
                Action::SetAudio { source } => {
                    let lt = m.title.and_then(|t| titles.get(t as usize - 1));
                    let n = lt.and_then(|lt| lt.audio_sources.iter().position(|s| s == source)).unwrap_or(0) as u32 + 1;
                    [Some(hdmv::mov(audio_reg(m.title.unwrap_or(1)), Op::Imm(n))), clear(global_audio, GLOBAL_AUDIO)].into_iter().flatten().collect()
                }
                Action::SetSubtitle { source } => {
                    let lt = m.title.and_then(|t| titles.get(t as usize - 1));
                    let pg = match source.and_then(|s| lt.and_then(|lt| lt.subtitle_sources.iter().position(|x| *x == s))) {
                        Some(k) => k as u32 + 1,
                        None => SUB_OFF,
                    };
                    [Some(hdmv::mov(sub_reg(m.title.unwrap_or(1)), Op::Imm(pg))), clear(global_sub, GLOBAL_SUB)].into_iter().flatten().collect()
                }
                // Stored only, like the entry's own choice: the title objects apply it.
                Action::SetGlobalAudio { track } => vec![hdmv::mov(GLOBAL_AUDIO, Op::Imm(*track))],
                Action::SetGlobalSubtitle { track } => vec![hdmv::mov(GLOBAL_SUB, Op::Imm(track.unwrap_or(SUB_OFF)))],
                Action::CustomVm { .. } => vec![],
            };
            per.push(Some(cmds));
        }
        commands.push(per);
    }

    let mut objects = Vec::new();
    // First Play.
    let start = if opts.auto_start { hdmv::jump_title(1) } else { hdmv::jump_title(0) };
    objects.push(MovieObject { commands: [vec![hdmv::mov(RETURN_MENU, Op::Imm(0))], go(vec![start], 0, 0)].concat(), resume: false });
    // Top Menu: always a fresh entry; a title's end may have left the menu to return to.
    let mut top = Vec::new();
    if intro {
        top.push(hdmv::mov(ENTRY, Op::Imm(0)));
    }
    let at = top.len() as u32;
    top.extend([
        hdmv::compare(Op::Gpr(RETURN_MENU), Cmp::Eq, Op::Imm(0)),
        hdmv::goto(at + 5),
        hdmv::mov(TMP, Op::Gpr(RETURN_MENU)),
        hdmv::mov(RETURN_MENU, Op::Imm(0)),
        hdmv::jump_object_op(Op::Gpr(TMP)),
        hdmv::jump_object(menu_obj(first_title_menu)),
    ]);
    objects.push(MovieObject { commands: top, resume: false });
    // Menus restart their clip if it ever ends (a still waits forever, but the player may still
    // end the item); the selected button lives in PSR10, so it survives the loop after the first
    // button was selected once.
    for (i, t) in traits.iter().enumerate() {
        let pl = i as u32;
        // onceActivate: the start button's commands run when the clip ends (no infinite still on
        // that page, see `render_page`). Button commands contain no Goto, so they can be inlined.
        // A start action that does not jump away falls through to the replay below.
        let act: Vec<Command> = t.activate.and_then(|n| commands[i].get(n).cloned().flatten()).unwrap_or_default();
        let cmds = if t.intro {
            // Fresh entry: intro + first loop, then loop from the mark behind the intro. After
            // paging: straight to the loop (the intro never plays twice in a row).
            let mut c = vec![hdmv::mov(PAGE, Op::Imm(i as u32))];
            if t.has_buttons {
                c.push(hdmv::set_button_page(1));
            }
            let at = c.len() as u32;
            c.extend([
                hdmv::compare(Op::Gpr(ENTRY), Cmp::Eq, Op::Imm(1)),
                hdmv::goto(at + 4),
                hdmv::play_pl(pl),
                hdmv::goto(at + 5 + !act.is_empty() as u32),
                hdmv::mov(ENTRY, Op::Imm(0)),
                hdmv::play_pl_at_mark(Op::Imm(pl), Op::Imm(1)),
            ]);
            c.extend(act);
            c.push(hdmv::goto(at + 5));
            c
        } else {
            let first = if t.has_buttons { vec![hdmv::set_button_page(1)] } else { vec![] };
            let at = first.len() as u32;
            [first, vec![hdmv::play_pl(pl)], act, vec![hdmv::goto(at)]].concat()
        };
        objects.push(MovieObject { commands: cmds, resume: false });
    }
    // Titles (one per file): play from the mark in GPR1, then what the playback options say.
    let g_count = groups.len();
    let mut t = 0usize;
    for (g, members) in groups.iter().enumerate() {
        let g = g + 1;
        for k in 0..members.len() {
            t += 1;
            let pl = title_playlist(m_count, t as u32);
            let used = |audio: bool| {
                layout.menus.iter().filter(|m| m.title.unwrap_or(1) == g as u32).flat_map(|m| &m.elements).any(|e| match e.action {
                    Some(Action::SetAudio { .. }) => audio,
                    Some(Action::SetSubtitle { .. }) => !audio,
                    _ => false,
                })
            };
            let mut c = apply_stream_choice(g as u32, used(true), used(false));
            let lt = titles.get(g - 1);
            let count = |audio: bool| lt.map_or(0, |lt| if audio { lt.audio_sources.len() } else { lt.subtitle_sources.len() }) as u32;
            apply_streams(
                &mut c,
                global_audio.then_some((GLOBAL_AUDIO, Some(count(true)))),
                global_sub.then_some((GLOBAL_SUB, Some(count(false)))),
            );
            c.extend([hdmv::play_pl_at_mark(Op::Imm(pl), Op::Gpr(MARK)), hdmv::mov(MARK, Op::Imm(0))]);
            if k + 1 < members.len() {
                c.push(hdmv::jump_title(t as u32 + 1));
                objects.push(MovieObject { commands: c, resume: false });
                continue;
            }
            let next = if g < g_count {
                Some(first_file(g as u32 + 1))
            } else if opts.loop_playback {
                Some(first_file(1))
            } else {
                None
            };
            // Back to a menu through the Top Menu title (see RETURN_MENU).
            let menu_cmds = |idx: usize| {
                if idx == first_title_menu {
                    vec![hdmv::jump_title(0)]
                } else {
                    vec![hdmv::mov(RETURN_MENU, Op::Imm(menu_obj(idx))), hdmv::jump_title(0)]
                }
            };
            let main = main_menu(g as u32);
            // Per-entry end action. While Play All runs (FLAG) it keeps advancing like `Default`
            // does; only `Loop` wins over Play All. `Next` on the last entry behaves like `MainMenu`.
            let menu_end = match after.get(g - 1).copied().unwrap_or_default() {
                AfterPlayback::Default => None,
                AfterPlayback::Loop => {
                    c.push(hdmv::jump_title(first_file(g as u32)));
                    objects.push(MovieObject { commands: c, resume: false });
                    continue;
                }
                AfterPlayback::Next if g < g_count => {
                    c.push(hdmv::jump_title(first_file(g as u32 + 1)));
                    objects.push(MovieObject { commands: c, resume: false });
                    continue;
                }
                AfterPlayback::Next | AfterPlayback::MainMenu => Some(main),
                AfterPlayback::TitleMenu => Some(own_menu(g as u32).unwrap_or(main)),
            };
            if let Some(idx) = menu_end {
                match next {
                    Some(n) => {
                        let at = c.len() as u32;
                        c.extend([hdmv::compare(Op::Gpr(FLAG), Cmp::Ne, Op::Imm(1)), hdmv::goto(at + 3), hdmv::jump_title(n)]);
                        c.extend(menu_cmds(idx));
                    }
                    None => c.extend([vec![hdmv::mov(FLAG, Op::Imm(0))], menu_cmds(idx)].concat()),
                }
                objects.push(MovieObject { commands: c, resume: false });
                continue;
            }
            let to_menu_idx = if !opts.return_to_title_menu { own_menu(g as u32) } else { None }.unwrap_or(main);
            let to_menu = menu_cmds(to_menu_idx);
            if opts.play_sequentially {
                match next {
                    Some(n) => c.push(hdmv::jump_title(n)),
                    None => c.extend([vec![hdmv::mov(FLAG, Op::Imm(0))], to_menu].concat()),
                }
            } else {
                let single_end = if opts.loop_playback { vec![hdmv::jump_title(first_file(g as u32))] } else { to_menu };
                match next {
                    // The compare guards one command only: skip over the whole single end with a Goto.
                    Some(n) => {
                        let at = c.len() as u32;
                        c.extend([hdmv::compare(Op::Gpr(FLAG), Cmp::Ne, Op::Imm(1)), hdmv::goto(at + 3), hdmv::jump_title(n)]);
                        c.extend(single_end);
                    }
                    None => c.extend([vec![hdmv::mov(FLAG, Op::Imm(0))], single_end].concat()),
                }
            }
            objects.push(MovieObject { commands: c, resume: false });
        }
    }
    if intro {
        // Only a paging jump keeps the entry flag; titles and other menus start fresh.
        objects.push(MovieObject {
            commands: vec![
                hdmv::mov(ENTRY, Op::Imm(0)),
                hdmv::compare(Op::Gpr(NEXT_KIND), Cmp::Eq, Op::Imm(KIND_TITLE)),
                hdmv::goto(6),
                hdmv::compare(Op::Gpr(NEXT_KIND), Cmp::Eq, Op::Imm(KIND_PAGED)),
                hdmv::mov(ENTRY, Op::Imm(1)),
                hdmv::jump_object_op(Op::Gpr(NEXT_INDEX)),
                hdmv::jump_title_op(Op::Gpr(NEXT_INDEX)),
            ],
            resume: false,
        });
    }
    BdNav { objects, title_objects: (1..=t_count).map(|t| title_obj(t) as u16).collect(), commands }
}

/// Navigation of a disc without menus: First Play starts title 1, every title object plays its
/// own playlist and enters the next title with `JumpTitle`; the last one just ends. Playlist `t-1`
/// is title `t`.
pub fn plan_without_menus(titles: usize) -> BdNav {
    let mut objects = vec![
        MovieObject { commands: vec![hdmv::jump_title(1)], resume: false },
        MovieObject { commands: vec![hdmv::jump_title(1)], resume: false },
    ];
    for t in 1..=titles {
        let mut commands = vec![hdmv::play_pl(t as u32 - 1)];
        if t < titles {
            commands.push(hdmv::jump_title(t as u32 + 1));
        }
        objects.push(MovieObject { commands, resume: false });
    }
    BdNav { objects, title_objects: (0..titles).map(|t| 2 + t as u16).collect(), commands: Vec::new() }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// One menu ready for encoding and muxing.
#[derive(Debug, Clone)]
pub struct BdPage {
    pub media: CustomMenuMedia,
    pub audio: Option<ClipSource>,
    /// Length of the clip: the loop, plus the intro in front of it if there is one.
    pub secs: f64,
    pub moving: bool,
    /// The playlist item holds its last frame forever (`still_mode` 2): still pages and `once`.
    pub still: bool,
    /// `None` for a menu without buttons.
    pub igs: Option<IgMenu>,
    /// Intro frames to composite (`secs` then covers intro + loop).
    pub intro: Option<Intro>,
    pub warnings: Vec<String>,
}

/// BD frame-rate code of the ICS video descriptor.
pub fn frame_rate_code(rate: BdRate) -> u8 {
    match rate.fps {
        (24000, 1001) => 1,
        (24, 1) => 2,
        (25, 1) => 3,
        (30000, 1001) => 4,
        (50, 1) => 6,
        _ => 7,
    }
}

/// Alpha steps of the highlight palette (text edges keep their anti-aliasing).
const ALPHA_STEPS: u32 = 16;

struct Palette {
    entries: Vec<[u8; 4]>,
    /// Colour -> 1-based palette index, kept in sync with `entries` (avoids a linear scan per pixel).
    lookup: std::collections::HashMap<[u8; 4], u8>,
    /// Alpha levels (`ALPHA_STEPS`, or fewer to shrink the display set).
    steps: u32,
}

impl Palette {
    /// Index of `[r, g, b, a]` (index 0 = transparent); `None` when all 255 colours are used.
    fn index(&mut self, px: [u8; 4]) -> Option<u8> {
        if px[3] == 0 {
            return Some(0);
        }
        let a = ((px[3] as u32 * self.steps + 127) / 255).max(1) * 255 / self.steps;
        let key = [px[0], px[1], px[2], a as u8];
        match self.lookup.get(&key) {
            Some(&i) => Some(i),
            None if self.entries.len() < 255 => {
                self.entries.push(key);
                let i = self.entries.len() as u8;
                self.lookup.insert(key, i);
                Some(i)
            }
            None => None,
        }
    }
}

struct Draw<'a> {
    layout: &'a CustomLayout,
    menu: &'a CustomMenu,
    titles: &'a [LayoutTitle],
    frame: MenuFrame,
    /// The page plays its intro (see [`has_intro`]).
    intro: bool,
}

fn io_err(p: &Path, e: &dyn std::fmt::Display) -> LayoutError {
    LayoutError(vec![format!("{}: {e}", p.display())])
}

/// Highlight shape of an overlay mask (grey shape on black, transparent = off); `None` if nothing lights up.
fn mask_coverage(img: &RgbaImage) -> Option<menu::Coverage> {
    let mut cov = menu::Coverage::new(img.width(), img.height());
    let mut lit = false;
    for (i, p) in img.pixels().enumerate() {
        if p[3] >= 128 && (p[0] as u32 + p[1] as u32 + p[2] as u32) / 3 > 16 {
            cov.data[i] = 1.0;
            lit = true;
        }
    }
    lit.then_some(cov)
}

/// Highlight picture of one button state: glyph shape for text, frame for everything else.
fn highlight_image(rect: Rect, cov: Option<&menu::Coverage>, origin: (i64, i64), color: [u8; 3], alpha: u8) -> RgbaImage {
    let (w, h) = (rect.x1 - rect.x0, rect.y1 - rect.y0);
    let mut img = RgbaImage::new(w, h);
    match cov {
        Some(cov) => {
            for py in 0..h {
                for px in 0..w {
                    let v = cov.at(rect.x0 as i64 + px as i64 - origin.0, rect.y0 as i64 + py as i64 - origin.1);
                    if v > 0.05 {
                        img.put_pixel(px, py, image::Rgba([color[0], color[1], color[2], (v.min(1.0) * alpha as f32).round() as u8]));
                    }
                }
            }
        }
        None => {
            let t = (w.min(h) / 20).clamp(3, 8);
            for py in 0..h {
                for px in 0..w {
                    if px < t || px >= w - t.min(w) || py < t || py >= h - t.min(h) {
                        img.put_pixel(px, py, image::Rgba([color[0], color[1], color[2], alpha]));
                    }
                }
            }
        }
    }
    img
}

/// One button's highlight pictures before they become IG objects.
struct Pending {
    rect: Rect,
    selected: RgbaImage,
    activated: RgbaImage,
    element: usize,
}

/// Bounding box `(x, y, w, h)` of the non-transparent pixels of both pictures.
fn opaque_bounds(a: &RgbaImage, b: &RgbaImage) -> Option<(u32, u32, u32, u32)> {
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0, 0);
    for img in [a, b] {
        for (x, y, p) in img.enumerate_pixels() {
            if p[3] != 0 {
                (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1));
            }
        }
    }
    (x1 > x0).then(|| (x0, y0, x1 - x0, y1 - y0))
}

/// IG palette, objects and (possibly cropped) button rectangles of a page.
struct IgSet {
    pal: Palette,
    objects: Vec<IgObject>,
    rects: Vec<Rect>,
}

/// Palette-indexes and run-length encodes the button pictures: `steps` alpha levels, `crop` cuts every
/// object to its non-transparent bounding box.
fn ig_set(pending: &[Pending], steps: u32, crop: bool, menu_name: &str) -> Result<IgSet, LayoutError> {
    let mut pal = Palette { entries: Vec::new(), lookup: Default::default(), steps };
    let mut objects = Vec::new();
    let mut rects = Vec::new();
    let mut budget = 0u64;
    for (i, p) in pending.iter().enumerate() {
        let mut rect = p.rect;
        let mut pics = [std::borrow::Cow::Borrowed(&p.selected), std::borrow::Cow::Borrowed(&p.activated)];
        if let Some((x, y, w, h)) = crop.then(|| opaque_bounds(&p.selected, &p.activated)).flatten() {
            pics = pics.map(|img| std::borrow::Cow::Owned(imageops::crop_imm(&*img, x, y, w, h).to_image()));
            rect = Rect { x0: rect.x0 + x, y0: rect.y0 + y, x1: rect.x0 + x + w, y1: rect.y0 + y + h };
        }
        let (w, h) = (rect.x1 - rect.x0, rect.y1 - rect.y0);
        for (k, img) in pics.iter().enumerate() {
            let mut px = Vec::with_capacity((w * h) as usize);
            for q in img.pixels() {
                let Some(idx) = pal.index(q.0) else {
                    return Err(LayoutError(vec![format!("Menu '{menu_name}': too many different button colours for the Blu-ray palette (255)")]));
                };
                px.push(idx);
            }
            budget += w as u64 * h as u64;
            objects.push(IgObject { id: (2 * i + k) as u16, width: w as u16, height: h as u16, rle: igs::rle_encode(&px, w as usize, h as usize) });
        }
        rects.push(rect);
    }
    if budget > IG_OBJECT_BUDGET {
        return Err(LayoutError(vec![format!(
            "Menu '{menu_name}': the button graphics are too large for Blu-ray memory ({} MiB, max. 16) – use smaller buttons",
            budget / 1024 / 1024
        )]));
    }
    Ok(IgSet { pal, objects, rects })
}

/// Builds the IG menu with `build(alpha steps, crop)`, trying coarser versions (fewer anti-aliasing
/// levels, cropped objects: longer RLE runs) until the display set is within `limit` bytes. Returns the
/// first that fits, else the smallest, and whether one fit.
fn fit_budget(mut build: impl FnMut(u32, bool) -> Result<IgMenu, LayoutError>, limit: usize) -> Result<(IgMenu, bool), LayoutError> {
    let mut best: Option<(IgMenu, usize)> = None;
    for (steps, crop) in [(ALPHA_STEPS, false), (4, true), (2, true)] {
        let ig = build(steps, crop)?;
        let size = igs::build_sup(&ig).len();
        if size <= limit {
            return Ok((ig, true));
        }
        if best.as_ref().is_none_or(|b| size < b.1) {
            best = Some((ig, size));
        }
    }
    Ok((best.expect("at least one attempt").0, false))
}

/// Box of an element in frame pixels (keys scale like [`frame_box`], but stay fractional).
fn frame_key(k: &ElementKey, canvas: Canvas, frame: MenuFrame) -> ElementKey {
    let (sx, sy) = (frame.width as f64 / canvas.width as f64, frame.height as f64 / canvas.height as f64);
    ElementKey { x: k.x * sx, y: k.y * sy, w: k.w * sx, h: k.h * sy, ..*k }
}

struct RenderPageParams<'a> {
    commands: &'a [Option<Vec<Command>>],
    default_selected_none: bool,
    rate: BdRate,
    out_dir: &'a Path,
    prefix: &'a str,
    default_secs: f64,
}

/// Renders menu `index`: static layers (PNG), the IG stream data and the clip description. A page
/// with an intro also gets the sprites its intro frames are composited from.
fn render_page(d: &Draw, p: RenderPageParams<'_>) -> Result<BdPage, LayoutError> {
    let RenderPageParams { commands, default_selected_none, rate, out_dir, prefix, default_secs } = p;
    let (layout, menu, frame) = (d.layout, d.menu, d.frame);
    let canvas = layout.canvas;
    let (fw, fh) = (frame.width, frame.height);
    let mut warnings = Vec::new();
    let mut stack = crate::layout::LayerStack::new(fw, fh);
    let alpha = (layout.highlight.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;

    let mut sprites: Vec<Sprite> = Vec::new();
    let mut pending: Vec<Pending> = Vec::new();
    let mut indicators: Vec<Indicator> = Vec::new();
    for (n, e) in menu.elements.iter().enumerate() {
        let (x, y, w, h) = frame_box(e, canvas, frame);
        let unrotated = is_unrotated(e.rotation);
        // An indicator is not part of the picture: it only shows in its button's highlight.
        let indicator = e.indicator_for.is_some();
        let opacity = if indicator { 0 } else { (e.opacity.clamp(0.0, 1.0) * 255.0).round() as u8 };
        let mut text_cov: Option<(menu::Coverage, i64, i64)> = None;
        // Sprite of this element: its keys only apply to unrotated elements.
        let sprite = |pixels: Pixels, rx: i64, ry: i64, rw: u32, rh: u32| {
            let keys = if unrotated { e.intro.iter().map(|k| frame_key(k, canvas, frame)).collect() } else { Vec::new() };
            Sprite { pixels, rect: (rx as f64, ry as f64, rw as f64, rh as f64), opacity: e.opacity, keys }
        };
        let visible = !indicator && (e.opacity > 0.0 || !e.intro.is_empty());
        match &e.content {
            c @ Content::Text { .. } => {
                let (img, cov) = draw_text_element(c, w, h, canvas, frame);
                let (img, rx, ry) = rotate_rgba(img, e.rotation, frame.pixel_aspect, (x, y));
                let (rw, rh) = img.dimensions();
                stack.draw(&img, rx, ry, opacity);
                if d.intro && visible {
                    sprites.push(sprite(Pixels::Image(img), rx, ry, rw, rh));
                }
                text_cov = Some(rotate_coverage(cov, e.rotation, frame.pixel_aspect, (x, y)));
            }
            Content::Image { src, fit, crop } => {
                // Cached: every page of a menu repeats the same (possibly 4K) background.
                let decoded = crate::menu::open_rgba_cached(Path::new(src)).map_err(|err| io_err(Path::new(src), &err))?;
                let cropped;
                let src_img = match crop {
                    Some(c) => {
                        cropped = crop_normalized(&decoded.0, c);
                        &cropped
                    }
                    None => &decoded.0,
                };
                let fitted = fit_image(src_img, w, h, *fit, frame.pixel_aspect, false);
                // An invisible image button is a template overlay mask: its bright, opaque pixels are the highlight.
                if e.action.is_some() && e.opacity == 0.0 {
                    text_cov = mask_coverage(&fitted).map(|cov| rotate_coverage(cov, e.rotation, frame.pixel_aspect, (x, y)));
                }
                let (img, rx, ry) = rotate_rgba(fitted, e.rotation, frame.pixel_aspect, (x, y));
                let (rw, rh) = img.dimensions();
                stack.draw(&img, rx, ry, opacity);
                if d.intro && visible {
                    sprites.push(sprite(Pixels::Image(img), rx, ry, rw, rh));
                }
            }
            Content::Icon { icon, color } => {
                let rgb = parse_color(color).unwrap_or([255, 255, 255]);
                let raw = crate::icons::render_icon(icon, rgb, w, h, frame.pixel_aspect).unwrap_or_else(|| RgbaImage::new(w, h));
                let cov = icon_coverage(&raw);
                let (img, rx, ry) = rotate_rgba(raw, e.rotation, frame.pixel_aspect, (x, y));
                let (rw, rh) = img.dimensions();
                stack.draw(&img, rx, ry, opacity);
                if d.intro && visible {
                    sprites.push(sprite(Pixels::Image(img), rx, ry, rw, rh));
                }
                text_cov = Some(rotate_coverage(cov, e.rotation, frame.pixel_aspect, (x, y)));
            }
            Content::Rect { color, border_color, border_width } => {
                let fill = parse_color(color).unwrap_or([255, 255, 255]);
                let raw = rect_image(fill, rect_border(border_color, border_width, canvas, frame, w, h), w, h, 255);
                let (img, rx, ry) = rotate_rgba(raw, e.rotation, frame.pixel_aspect, (x, y));
                let (rw, rh) = img.dimensions();
                stack.draw(&img, rx, ry, opacity);
                if d.intro && visible {
                    sprites.push(sprite(Pixels::Image(img), rx, ry, rw, rh));
                }
            }
            Content::Video { title, start_secs, fit, path } => {
                let vid_rot = video_rotation_deg(e.rotation).unwrap_or(0);
                let layer = MenuLayer::Video {
                    clip: video_clip(d.titles, *title, *start_secs, path.as_ref()),
                    x: x.max(0) as u32,
                    y: y.max(0) as u32,
                    width: w,
                    height: h,
                    rotation: vid_rot,
                    fit: *fit,
                    opacity: e.opacity,
                };
                if let Some(slot_idx) = stack.push_video(layer, x, y, w, h, d.intro && visible) {
                    sprites.push(sprite(Pixels::Slot { index: slot_idx, width: w, height: h }, x, y, w, h));
                }
            }
        }
        if let Some(target) = e.indicator_for.as_deref() {
            if let Some(rect) = bd_button_rect(e, canvas, frame) {
                indicators.push((target, rect, text_cov, (x, y)));
            }
            continue;
        }
        if commands.get(n).is_none_or(Option::is_none) {
            continue;
        }
        let Some(rect) = bd_button_rect(e, canvas, frame) else {
            warnings.push(format!("{}: button lies outside the picture and was skipped", element_name(e, n)));
            continue;
        };
        let (hl, sel) = button_colors(layout, e);
        let (cov, origin) = match &text_cov {
            Some((c, ox, oy)) => (Some(c), (*ox, *oy)),
            None => (None, (x, y)),
        };
        pending.push(Pending {
            rect,
            selected: highlight_image(rect, cov, origin, hl, alpha),
            activated: highlight_image(rect, cov, origin, sel, alpha),
            element: n,
        });
    }
    let (layers, mut slots) = stack.finish(out_dir, prefix)?;
    merge_indicators(layout, menu, &mut pending, indicators, alpha, &mut warnings);

    // The intro: whole frames, ending where the loop (mark 1, IG composition) starts.
    let intro = d.intro.then(|| {
        let frames = menu_anim::intro_frames(menu.intro_secs.unwrap_or(0.0), rate);
        let ticks = menu_anim::intro_ticks(frames, rate);
        let end = sprites.iter().flat_map(|s| s.keys.iter().map(|k| k.t)).fold(0.0f64, f64::max);
        Intro {
            frames,
            secs: ticks as f64 / 90_000.0,
            ticks,
            end,
            sprites: std::mem::take(&mut sprites),
            slots: std::mem::take(&mut slots),
        }
    });

    // IG stream: palette, objects, buttons with their neighbours. Every menu object selects
    // button 1 (`SetButtonPage(1)`), so the first button without auto-action goes first: an
    // auto-action button selected on entry would fire at once (and could loop).
    let auto = |p: &Pending| menu.elements[p.element].auto_execute;
    if let Some(k) = pending.iter().position(|p| !auto(p)) {
        pending[..=k].rotate_right(1);
    }
    let mut buttons: Vec<MenuButton> = pending
        .iter()
        .enumerate()
        .map(|(i, p)| MenuButton {
            name: format!("b{}", i + 1),
            template_index: p.element,
            location: "CUSTOM".into(),
            rect: p.rect,
            action: ButtonAction::Commands(String::new()),
            label: None,
            thumbnail: None,
            clip: None,
            nav: Navigation::default(),
            auto_action: auto(p),
        })
        .collect();
    author::compute_navigation(&mut buttons);
    apply_nav_overrides(menu, &mut buttons);
    let id_of = |name: &Option<String>| name.as_ref().and_then(|n| n[1..].parse::<u16>().ok()).unwrap_or(0);
    let make_ig = |steps: u32, crop: bool| -> Result<IgMenu, LayoutError> {
        let IgSet { pal, objects, rects } = ig_set(&pending, steps, crop, &menu.name)?;
        let ig_buttons: Vec<IgButton> = pending
            .iter()
            .enumerate()
            .map(|(i, p)| IgButton {
                id: i as u16 + 1,
                x: rects[i].x0 as u16,
                y: rects[i].y0 as u16,
                up: id_of(&buttons[i].nav.up),
                down: id_of(&buttons[i].nav.down),
                left: id_of(&buttons[i].nav.left),
                right: id_of(&buttons[i].nav.right),
                normal: 0xFFFF,
                selected: (2 * i) as u16,
                activated: (2 * i + 1) as u16,
                auto_action: buttons[i].auto_action,
                commands: commands[p.element].clone().unwrap_or_default(),
            })
            .collect();
        let mut palette = vec![[16u8, 128, 128, 0]; 256];
        for (i, e) in pal.entries.iter().enumerate() {
            let [y, cr, cb] = igs::rgb_to_ycrcb(e[0], e[1], e[2]);
            palette[i + 1] = [y, cr, cb, e[3]];
        }
        Ok(IgMenu {
            width: fw as u16,
            height: fh as u16,
            frame_rate_code: frame_rate_code(rate),
            ui_model: 0,
            default_selected: if default_selected_none { None } else { Some(1) },
            palette,
            buttons: ig_buttons,
            objects,
            // The buttons appear with the first frame of the loop.
            pts: intro.as_ref().map_or(0, |i| i.ticks as u32),
        })
    };
    let igs = if pending.is_empty() {
        None
    } else if intro.is_some() {
        let (ig, fits) = fit_budget(make_ig, IG_BUDGET)?;
        if !fits {
            warnings.push("Button graphics are very large – buttons appear with a delay on some players".into());
        }
        Some(ig)
    } else {
        Some(make_ig(ALPHA_STEPS, false)?)
    };

    let background = match (&menu.background.video, &menu.background.image) {
        (Some(v), _) => MenuBackground::Video { clip: video_clip(d.titles, v.title, v.start_secs, v.path.as_ref()), blur: menu.background.blur },
        (None, Some(img)) => MenuBackground::Image { path: PathBuf::from(img), blur: menu.background.blur },
        (None, None) => MenuBackground::Color(parse_color(&menu.background.color).unwrap_or([0, 0, 0])),
    };
    let (audio, warn) = menu_audio(menu, d.titles);
    warnings.extend(warn);
    let moving = matches!(background, MenuBackground::Video { .. })
        || layers.iter().any(|l| matches!(l, MenuLayer::Video { .. }))
        || audio.is_some()
        || intro.is_some();
    // `once` holds the last frame with an infinite still. `onceActivate` must end the item so the
    // menu object reaches the start button's commands: no still, the hold is part of the clip.
    // shortcut: on a moving page the timeout extends the clip (the background keeps moving) instead of
    // freezing its last frame; upgrade with a timed still (`still_mode` 1) once it is verified on PS4.
    let mode = menu.play_mode.unwrap_or_default();
    let timeout = menu.timeout_secs.unwrap_or(0.0).clamp(0.0, 254.0);
    let activate = mode == MenuPlayMode::OnceActivate;
    let still = match mode {
        MenuPlayMode::Loop => !moving,
        MenuPlayMode::Once => true,
        MenuPlayMode::OnceActivate => false,
    };
    let loop_secs = match (moving, activate) {
        (true, _) => menu.duration_secs.unwrap_or(default_secs).clamp(1.0, 600.0) + if activate { timeout } else { 0.0 },
        (false, true) => timeout.max(STILL_SECS),
        (false, false) => STILL_SECS,
    };
    // A page with an intro is one clip: the intro, then the loop.
    let secs = loop_secs + intro.as_ref().map_or(0.0, |i| i.secs);
    Ok(BdPage {
        media: CustomMenuMedia { background, overlay: menu.background.overlay, layers },
        audio,
        secs,
        moving,
        still,
        igs,
        intro,
        warnings,
    })
}

/// Target button id, box, highlight shape (coverage and its origin) and the box origin for a
/// shape-less indicator.
type Indicator<'a> = (&'a str, Rect, Option<(menu::Coverage, i64, i64)>, (i64, i64));

/// Adds every indicator's shape to its button's selected / activated pictures (in the button's
/// colours) and grows the button rectangle to the union of both boxes. An indicator whose union
/// would overlap another button, or whose button is missing, is left out with a warning.
fn merge_indicators(
    layout: &CustomLayout,
    menu: &CustomMenu,
    pending: &mut [Pending],
    indicators: Vec<Indicator>,
    alpha: u8,
    warnings: &mut Vec<String>,
) {
    for (target, ind, cov, fallback) in indicators {
        let Some(k) = pending.iter().position(|p| !target.is_empty() && menu.elements[p.element].id == target) else {
            warnings.push(format!("Indicator for '{target}': no such button on this menu – left out"));
            continue;
        };
        let old = pending[k].rect;
        let rect = Rect { x0: old.x0.min(ind.x0), y0: old.y0.min(ind.y0), x1: old.x1.max(ind.x1), y1: old.y1.max(ind.y1) };
        if pending.iter().enumerate().any(|(j, q)| j != k && overlaps(rect, q.rect)) {
            warnings.push(format!("Indicator for '{target}' would overlap another button – left out"));
            continue;
        }
        let (hl, sel) = button_colors(layout, &menu.elements[pending[k].element]);
        let (c, origin) = match &cov {
            Some((c, ox, oy)) => (Some(c), (*ox, *oy)),
            None => (None, fallback),
        };
        let grow = |button: &RgbaImage, color: [u8; 3]| {
            let mut img = RgbaImage::new(rect.x1 - rect.x0, rect.y1 - rect.y0);
            let at = |r: Rect| ((r.x0 - rect.x0) as i64, (r.y0 - rect.y0) as i64);
            imageops::overlay(&mut img, &highlight_image(ind, c, origin, color, alpha), at(ind).0, at(ind).1);
            imageops::overlay(&mut img, button, at(old).0, at(old).1);
            img
        };
        let p = &mut pending[k];
        (p.selected, p.activated) = (grow(&p.selected, hl), grow(&p.activated, sel));
        p.rect = rect;
    }
}

/// Renders every menu of the layout into `out_dir` (`bm<NN>_*` layer files).
pub fn render_pages(
    layout: &CustomLayout,
    titles: &[LayoutTitle],
    frame: MenuFrame,
    rate: BdRate,
    nav: &BdNav,
    out_dir: &Path,
    default_secs: f64,
) -> Result<Vec<BdPage>, LayoutError> {
    use rayon::prelude::*;
    // Pages are independent; collect every result first, then fail on the lowest-index error like the serial loop did.
    let pages: Vec<Result<BdPage, LayoutError>> = layout
        .menus
        .par_iter()
        .enumerate()
        .map(|(i, menu)| {
            let d = Draw { layout, menu, titles, frame, intro: has_intro(layout, menu) };
            // Every menu selects its first button with SetButtonPage before its loop, so the ICS
            // has no default and a restarted clip keeps the focus (PSR10).
            let prefix = format!("bm{:02}", i + 1);
            let mut page = render_page(
                &d,
                RenderPageParams {
                    commands: &nav.commands[i],
                    default_selected_none: true,
                    rate,
                    out_dir,
                    prefix: &prefix,
                    default_secs,
                },
            )?;
            page.warnings = page.warnings.into_iter().map(|w| format!("Menu '{}': {w}", menu.name)).collect();
            Ok(page)
        })
        .collect();
    pages.into_iter().collect()
}

// ---------------------------------------------------------------------------
// Pop-up menu of a title
// ---------------------------------------------------------------------------

/// What a title's pop-up menu offers.
pub struct PopupSpec<'a> {
    /// The title's video frame and rate (the IG composition must match its clip).
    pub frame: MenuFrame,
    pub rate: BdRate,
    /// Marks of the title's playlist (chapters).
    pub chapters: usize,
    /// Labels of the disc's audio / subtitle tracks (stream numbers 1, 2, ...).
    pub audio: &'a [String],
    pub subs: &'a [String],
    /// Label of the "subtitles off" button.
    pub off: &'a str,
}

/// Rows of one column of the pop-up; chapter numbers fill up to [`POPUP_CHAPTER_COLS`] columns.
const POPUP_ROWS: usize = 8;
const POPUP_CHAPTER_COLS: usize = 5;
/// Display sets of the pop-up are repeated at least this often (seconds), see [`popup_starts`].
pub const POPUP_REPEAT_SECS: f64 = 30.0;

/// The pop-up IG menu of a title (`ui_model` 1, opened with the remote's pop-up key): chapter
/// numbers (LinkMK), audio tracks and subtitles incl. "off" (SetStream), as columns of buttons in
/// the lower left, drawn with the font and button colours of the layout's first text button so
/// it matches the top menu. `None` when the title has nothing to choose (one chapter, one audio
/// track, no subtitles) or the layout has no text element to take the look from.
/// shortcut: one page, at most `POPUP_CHAPTER_COLS * POPUP_ROWS` chapters and `POPUP_ROWS` tracks per
/// column (the rest is left out); add pages (SetButtonPage) when longer lists are needed.
pub fn popup_menu(layout: &CustomLayout, p: &PopupSpec<'_>) -> Option<IgMenu> {
    let theme = layout.menus.iter().flat_map(|m| &m.elements).filter(|e| matches!(e.content, Content::Text { .. })).min_by_key(|e| e.action.is_none())?;
    let Content::Text { color, .. } = &theme.content else { return None };
    let (hl, sel) = button_colors(layout, theme);
    let states = [parse_color(color).unwrap_or([255, 255, 255]), hl, sel];

    // Columns of (label, commands); the audio choice keeps the subtitle display state (PSR2 bit 31,
    // see `apply_streams`: SetStream always writes the display flag).
    type Item = (String, Vec<Command>);
    let mut columns: Vec<(bool, Vec<Item>)> = Vec::new();
    if p.chapters > 1 {
        let chapters: Vec<Item> = (0..p.chapters.min(POPUP_CHAPTER_COLS * POPUP_ROWS)).map(|k| ((k + 1).to_string(), vec![hdmv::link_mk(k as u32)])).collect();
        columns.extend(chapters.chunks(POPUP_ROWS).map(|c| (true, c.to_vec())));
    }
    if p.audio.len() > 1 {
        let audio = p.audio.iter().take(POPUP_ROWS).enumerate().map(|(k, label)| {
            let n = hdmv::audio_stream(k as u32 + 1);
            let cmds = vec![
                hdmv::mov(TMP, Op::Psr(2)),
                hdmv::and(TMP, Op::Imm(0x8000_0000)),
                hdmv::compare(Op::Gpr(TMP), Cmp::Ne, Op::Imm(0)),
                hdmv::set_stream(n | hdmv::PG_DISPLAY),
                hdmv::compare(Op::Gpr(TMP), Cmp::Eq, Op::Imm(0)),
                hdmv::set_stream(n),
            ];
            (label.clone(), cmds)
        });
        columns.push((false, audio.collect()));
    }
    if !p.subs.is_empty() {
        let subs = p.subs.iter().take(POPUP_ROWS - 1).enumerate().map(|(k, label)| (label.clone(), vec![hdmv::set_stream(hdmv::pg_stream_on(k as u32 + 1))]));
        columns.push((false, std::iter::once((p.off.to_string(), vec![hdmv::set_stream(0)])).chain(subs).collect()));
    }
    if columns.is_empty() {
        return None;
    }

    // Grid in frame pixels: unit = 1/18 of the height (60 px at 1080 lines). Chapter columns are
    // narrow (numbers), track columns wide; a wider gap separates the chapter block from the lists.
    let (fw, fh) = (p.frame.width, p.frame.height);
    let u = fh / 18;
    let gap = u / 6;
    let rows = columns.iter().map(|c| c.1.len()).max().unwrap_or(1) as u32;
    let top = fh - 2 * u - rows * (u + gap);
    let mut x = 2 * u;
    let mut rects = Vec::new();
    let mut items = Vec::new();
    let mut prev_narrow = None;
    for (narrow, col) in columns {
        if prev_narrow.is_some() && !(narrow && prev_narrow == Some(true)) {
            x += u - gap;
        }
        let w = if narrow { 2 * u } else { 6 * u };
        for (r, item) in col.into_iter().enumerate() {
            let y = top + r as u32 * (u + gap);
            rects.push(Rect { x0: x, y0: y, x1: (x + w).min(fw), y1: y + u });
            items.push(item);
        }
        x += w + gap;
        prev_narrow = Some(narrow);
    }

    // Palette: 0 transparent, 1 the panel, then `LEVELS` glyph coverage steps per state colour.
    // Fixed (not taken from the anti-aliased pixels): 1 + 3 * LEVELS entries.
    const LEVELS: u32 = 8;
    const PANEL: [u8; 4] = [0, 0, 0, 176];
    let mut palette = vec![[16u8, 128, 128, 0]; 256];
    let mut rgba = vec![PANEL];
    for c in states {
        for l in 1..=LEVELS {
            let mix = |a: u8, b: u8| ((a as u32 * (LEVELS - l) + b as u32 * l) / LEVELS) as u8;
            rgba.push([mix(PANEL[0], c[0]), mix(PANEL[1], c[1]), mix(PANEL[2], c[2]), mix(PANEL[3], 255)]);
        }
    }
    for (i, e) in rgba.iter().enumerate() {
        let [y, cr, cb] = igs::rgb_to_ycrcb(e[0], e[1], e[2]);
        palette[i + 1] = [y, cr, cb, e[3]];
    }

    let mut objects = Vec::new();
    for (i, (r, (label, _))) in rects.iter().zip(&items).enumerate() {
        let (w, h) = (r.x1 - r.x0, r.y1 - r.y0);
        let mut c = theme.content.clone();
        if let Content::Text { text, size, align, wrap, bg_color, shadow, outline_width, padding, .. } = &mut c {
            *text = label.clone();
            // Canvas units for a glyph height of ~55 % of the button.
            *size = h as f32 * 0.55 * layout.canvas.height as f32 / fh as f32;
            *align = "center".into();
            (*wrap, *bg_color, *shadow, *outline_width, *padding) = (false, None, false, None, None);
        }
        let (_, cov) = draw_text_element(&c, w, h, layout.canvas, p.frame);
        for s in 0..3u32 {
            let px: Vec<u8> = (0..w * h)
                .map(|k| match (cov.at((k % w) as i64, (k / w) as i64).clamp(0.0, 1.0) * LEVELS as f32).round() as u32 {
                    0 => 1,
                    l => (2 + s * LEVELS + l - 1) as u8,
                })
                .collect();
            objects.push(IgObject { id: (3 * i as u32 + s) as u16, width: w as u16, height: h as u16, rle: igs::rle_encode(&px, w as usize, h as usize) });
        }
    }

    let mut buttons: Vec<MenuButton> = rects
        .iter()
        .enumerate()
        .map(|(i, &rect)| MenuButton {
            name: format!("b{}", i + 1),
            template_index: i,
            location: "CUSTOM".into(),
            rect,
            action: ButtonAction::Commands(String::new()),
            label: None,
            thumbnail: None,
            clip: None,
            nav: Navigation::default(),
            auto_action: false,
        })
        .collect();
    author::compute_navigation(&mut buttons);
    let id_of = |name: &Option<String>, own: u16| name.as_ref().and_then(|n| n[1..].parse::<u16>().ok()).unwrap_or(own);
    let ig_buttons = buttons
        .iter()
        .zip(items)
        .enumerate()
        .map(|(i, (b, (_, commands)))| {
            let id = i as u16 + 1;
            IgButton {
                id,
                x: b.rect.x0 as u16,
                y: b.rect.y0 as u16,
                up: id_of(&b.nav.up, id),
                down: id_of(&b.nav.down, id),
                left: id_of(&b.nav.left, id),
                right: id_of(&b.nav.right, id),
                normal: 3 * i as u16,
                selected: 3 * i as u16 + 1,
                activated: 3 * i as u16 + 2,
                auto_action: false,
                commands,
            }
        })
        .collect();
    Some(IgMenu {
        width: fw as u16,
        height: fh as u16,
        frame_rate_code: frame_rate_code(p.rate),
        ui_model: 1,
        default_selected: Some(1),
        palette,
        buttons: ig_buttons,
        objects,
        pts: 0,
    })
}

/// Display-set starts of a title's pop-up (90 kHz from the clip start, for
/// [`igs::build_timed_sup`]): the title start, 1 s after every chapter mark and then at least every
/// [`POPUP_REPEAT_SECS`]. A player that jumps (LinkMK, chapter skip, time search) restarts its IG
/// decoder empty and only gets the menu back from the next set; one stamped at the mark itself
/// would arrive (DTS - mux lead) before the mark's IDR, where playback resumes.
pub fn popup_starts(marks: &[f64], duration_secs: f64) -> Vec<u32> {
    let mut points: Vec<f64> = marks.iter().filter(|&&m| m > 0.0).map(|m| m + 1.0).chain([duration_secs]).collect();
    points.sort_by(f64::total_cmp);
    let mut out = vec![0.0f64];
    for p in points {
        while p - out[out.len() - 1] > POPUP_REPEAT_SECS {
            let next = out[out.len() - 1] + POPUP_REPEAT_SECS;
            out.push(next);
        }
        out.push(p);
    }
    // The last set must be complete well before the clip ends (this also drops the end itself).
    out.retain(|&t| t == 0.0 || t < duration_secs - 2.0);
    out.dedup_by(|b, a| *b - *a < 1.0);
    // Tick 1, not 0: a `.sup` DTS of 0 means "none".
    out.into_iter().map(|t| ((t * 90_000.0) as u32).max(1)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{Background, Canvas, Element, ElementKey, Highlight, NavOverride};

    #[test]
    fn palette_indices_follow_first_use_order() {
        let mut p = Palette { entries: Vec::new(), lookup: Default::default(), steps: 16 };
        let seq = [[1, 2, 3, 255], [9, 9, 9, 0], [4, 5, 6, 255], [1, 2, 3, 255], [4, 5, 6, 255], [7, 8, 9, 255]];
        let got: Vec<_> = seq.iter().map(|&px| p.index(px)).collect();
        assert_eq!(got, [Some(1), Some(0), Some(2), Some(1), Some(2), Some(3)]);
        for n in 0..300u32 {
            p.index([(n >> 8) as u8, n as u8, 77, 255]);
        }
        assert_eq!(p.entries.len(), 255);
        assert_eq!(p.index([250, 250, 250, 255]), None);
    }

    fn title(chapters: usize) -> LayoutTitle {
        LayoutTitle {
            label: "T".into(),
            chapters,
            duration_secs: 100.0,
            clip: ClipSource { path: "a.mkv".into(), start_secs: 10.0, has_audio: true },
            parts: vec![],
            audio_sources: vec![1, 2],
            subtitle_sources: vec![3],
            audio_labels: vec![],
            subtitle_labels: vec![],
        }
    }

    fn button(x: f64, y: f64, action: Action) -> Element {
        Element { indicator_for: None,
            id: String::new(),
            x,
            y,
            w: 400.0,
            h: 100.0,
            rotation: 0.0,
            opacity: 1.0,
            highlight: None,
            group: None,
            intro: Vec::new(),
            easter_egg: false,
            nav: None,
            auto_execute: false,
            content: Content::Text {
                text: "Play".into(),
                font: "Arial".into(),
                size: 48.0,
                color: "#ffffff".into(),
                align: "center".into(),
                bold: false,
                italic: false,
                shadow: false,
                wrap: true,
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
            action: Some(action),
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

    fn layout() -> CustomLayout {
        CustomLayout { title_screen: None, chapter_menus: None, aspect: None,
            version: 1,
            canvas: Canvas { width: 1920, height: 1080 },
            highlight: Highlight::default(),
            animations: true,
            fast_play: None,
            theme: None,
            settings_mode: None,
            menus: vec![
                menu("main", MenuRole::Title, None, vec![
                    button(100.0, 100.0, Action::PlayTitle { title: 1 }),
                    button(100.0, 300.0, Action::PlayChapter { title: 2, chapter: 3 }),
                    button(100.0, 500.0, Action::PlayAll),
                    button(100.0, 700.0, Action::menu("set")),
                ]),
                menu("set", MenuRole::Settings, Some(1), vec![
                    button(100.0, 100.0, Action::SetAudio { source: 2 }),
                    button(100.0, 300.0, Action::SetSubtitle { source: Some(3) }),
                    button(100.0, 500.0, Action::SetSubtitle { source: None }),
                ]),
            ],
        }
    }

    fn nav(opts: PlaybackOptions) -> BdNav {
        let l = layout();
        let t = [title(5), title(5)];
        let tr = [MenuTraits { moving: false, has_buttons: true, intro: false, activate: None }, MenuTraits { moving: true, has_buttons: true, intro: false, activate: None }];
        plan(&l, &t, &tr, opts, &[vec![5], vec![5]])
    }

    /// Entries `[a, b]` and `[c]`: three files, the second entry starts at title 3.
    fn merged_nav(opts: PlaybackOptions) -> BdNav {
        let l = layout();
        let t = [title(5), title(5)];
        let tr = [MenuTraits { moving: false, has_buttons: true, intro: false, activate: None }, MenuTraits { moving: true, has_buttons: true, intro: false, activate: None }];
        plan(&l, &t, &tr, opts, &[vec![2, 3], vec![5]])
    }

    #[test]
    fn merged_files_chain_and_resolve_chapters() {
        let n = merged_nav(PlaybackOptions::default());
        // 0 FP, 1 TM, 2/3 menus, 4/5/6 files.
        assert_eq!(n.objects.len(), 7);
        assert_eq!(n.title_objects, vec![4, 5, 6]);
        // The menu entry of the second group plays its first (only) file, HDMV title 3.
        assert_eq!(cmds(&n, 0, 0)[2], hdmv::jump_title(1));
        assert_eq!(cmds(&n, 0, 1), &[hdmv::mov(1, Op::Imm(2)), hdmv::mov(2, Op::Imm(0)), hdmv::jump_title(3)]);
        // Member 1 ends with an unconditional jump to member 2 (mark reset as before).
        assert_eq!(tail(&n, 4)[..], [hdmv::jump_title(2)]);
        // Last member of group 1: play-all continues with the first file of group 2.
        assert_eq!(tail(&n, 5)[..], [hdmv::compare(Op::Gpr(2), Cmp::Ne, Op::Imm(1)), hdmv::goto(19), hdmv::jump_title(3), hdmv::jump_title(0)]);
        assert_eq!(tail(&n, 6)[..], [hdmv::mov(2, Op::Imm(0)), hdmv::jump_title(0)]);

        let n = merged_nav(PlaybackOptions { play_sequentially: true, ..PlaybackOptions::default() });
        assert_eq!(tail(&n, 5)[..], [hdmv::jump_title(3)]);
        let n = merged_nav(PlaybackOptions { play_sequentially: true, loop_playback: true, ..PlaybackOptions::default() });
        assert_eq!(tail(&n, 6)[..], [hdmv::jump_title(1)], "the loop starts at the first file of entry 1");
        // Single-title loop repeats the whole entry, not just its last file.
        let n = merged_nav(PlaybackOptions { loop_playback: true, ..PlaybackOptions::default() });
        assert_eq!(tail(&n, 5)[..], [hdmv::compare(Op::Gpr(2), Cmp::Ne, Op::Imm(1)), hdmv::goto(19), hdmv::jump_title(3), hdmv::jump_title(1)]);
    }

    #[test]
    fn chapters_cross_member_boundaries() {
        let mut l = layout();
        l.menus[0].elements = vec![
            button(0.0, 0.0, Action::PlayChapter { title: 1, chapter: 2 }),
            button(0.0, 0.0, Action::PlayChapter { title: 1, chapter: 3 }),
            button(0.0, 0.0, Action::PlayChapter { title: 1, chapter: 5 }),
        ];
        let t = [title(5), title(5)];
        let tr = [MenuTraits { moving: false, has_buttons: true, intro: false, activate: None }, MenuTraits { moving: true, has_buttons: true, intro: false, activate: None }];
        let n = plan(&l, &t, &tr, PlaybackOptions::default(), &[vec![2, 3], vec![5]]);
        let go = |mark, title| [hdmv::mov(1, Op::Imm(mark)), hdmv::mov(2, Op::Imm(0)), hdmv::jump_title(title)];
        assert_eq!(cmds(&n, 0, 0), &go(1, 1), "chapter 2 is the last mark of file 1");
        assert_eq!(cmds(&n, 0, 1), &go(0, 2), "chapter 3 is the first mark of file 2");
        assert_eq!(cmds(&n, 0, 2), &go(2, 2));
    }

    /// Top Menu object: `head`, then the return-menu dispatch, else menu object `first`.
    fn top_menu(head: &[Command], first: u32) -> Vec<Command> {
        let at = head.len() as u32;
        [
            head,
            &[
                hdmv::compare(Op::Gpr(8), Cmp::Eq, Op::Imm(0)),
                hdmv::goto(at + 5),
                hdmv::mov(6, Op::Gpr(8)),
                hdmv::mov(8, Op::Imm(0)),
                hdmv::jump_object_op(Op::Gpr(6)),
                hdmv::jump_object(first),
            ][..],
        ]
        .concat()
    }

    /// BD-ROM Part 3 forbids JumpObject in Movie titles (the PS4 crashes at the title's end): only
    /// First Play, Top Menu, menus and the dispatcher (all run in interactive titles) may use it.
    #[test]
    fn movie_titles_never_jump_to_objects() {
        let is_jump_object = |c: &Command| c[0] & 0x1F == 0x01 && c[1] & 0x0F == 0;
        let check = |n: &BdNav, what: &str| {
            for &o in &n.title_objects {
                assert!(!n.objects[o as usize].commands.iter().any(is_jump_object), "{what}: title object {o}");
            }
        };
        for bits in 0..16u8 {
            let opts = PlaybackOptions {
                return_to_title_menu: bits & 1 != 0,
                play_sequentially: bits & 2 != 0,
                loop_playback: bits & 4 != 0,
                auto_start: bits & 8 != 0,
            };
            check(&nav(opts), &format!("{opts:?}"));
            check(&merged_nav(opts), &format!("merged {opts:?}"));
            let l = intro_layout();
            let t = [title(5), title(5)];
            let tr = traits(&l, &t, MenuFrame::square(1920, 1080));
            check(&plan(&l, &t, &tr, opts, &[vec![5], vec![5]]), &format!("intro {opts:?}"));
        }
        check(&plan_without_menus(3), "no menus");
        assert!(is_jump_object(&hdmv::jump_object(2)) && is_jump_object(&hdmv::jump_object_op(Op::Gpr(6))));
        assert!(!is_jump_object(&hdmv::jump_title(0)) && !is_jump_object(&hdmv::goto(1)));
    }

    /// Commands of title object `o` after its PlayPLatMark and mark reset.
    fn tail(n: &BdNav, o: usize) -> &[Command] {
        let c = &n.objects[o].commands;
        &c[c.iter().position(|x| *x == hdmv::mov(1, Op::Imm(0))).unwrap() + 1..]
    }

    fn cmds(n: &BdNav, menu: usize, el: usize) -> &[Command] {
        n.commands[menu][el].as_deref().unwrap()
    }

    #[test]
    fn object_numbers_and_buttons() {
        let n = nav(PlaybackOptions::default());
        // 0 FP, 1 TM, 2/3 menus, 4/5 titles
        assert_eq!(n.objects.len(), 6);
        assert_eq!(n.title_objects, vec![4, 5]);
        // Titles are only ever entered via JumpTitle, never JumpObject (VLC timebar).
        let all = n.objects.iter().flat_map(|o| o.commands.iter()).chain(n.commands.iter().flatten().flatten().flatten());
        assert!(all.into_iter().all(|c| *c != hdmv::jump_object(4) && *c != hdmv::jump_object(5)));
        // Play title 1: GPR1 = 0, GPR2 = 0, jump object 4.
        assert_eq!(cmds(&n, 0, 0), &[hdmv::mov(1, Op::Imm(0)), hdmv::mov(2, Op::Imm(0)), hdmv::jump_title(1)]);
        // Chapter 3 of title 2: mark index 2.
        assert_eq!(cmds(&n, 0, 1), &[hdmv::mov(1, Op::Imm(2)), hdmv::mov(2, Op::Imm(0)), hdmv::jump_title(2)]);
        // Play all: flag 1, title 1.
        assert_eq!(cmds(&n, 0, 2), &[hdmv::mov(1, Op::Imm(0)), hdmv::mov(2, Op::Imm(1)), hdmv::jump_title(1)]);
        assert_eq!(cmds(&n, 0, 3), &[hdmv::jump_object(3)]);
        // Subtitle off / on: settings buttons only store the choice (GPR16 audio / GPR17 subtitle of title 1).
        assert_eq!(cmds(&n, 1, 2), &[hdmv::mov(17, Op::Imm(0xFFFF))]);
        assert_eq!(cmds(&n, 1, 1), &[hdmv::mov(17, Op::Imm(1))]);
        // Audio source 2 = second audio track; keeps the display flag.
        let a = cmds(&n, 1, 0);
        assert_eq!(a, &[hdmv::mov(16, Op::Imm(2))]);
    }

    #[test]
    fn overlay_masks_light_their_bright_opaque_pixels() {
        let mut img = RgbaImage::new(4, 2);
        assert!(mask_coverage(&img).is_none(), "fully transparent: frame highlight instead");
        img.put_pixel(1, 0, image::Rgba([200, 200, 200, 255]));
        img.put_pixel(2, 0, image::Rgba([0, 0, 0, 255]));
        let cov = mask_coverage(&img).unwrap();
        assert_eq!((cov.at(1, 0), cov.at(2, 0), cov.at(0, 0)), (1.0, 0.0, 0.0));
    }

    #[test]
    fn menus_still_and_motion() {
        let n = nav(PlaybackOptions::default());
        // A still menu loops like a motion menu, in case the player ends its infinite still.
        assert_eq!(n.objects[2].commands, vec![hdmv::set_button_page(1), hdmv::play_pl(0), hdmv::goto(1)]);
        assert_eq!(n.objects[3].commands, vec![hdmv::set_button_page(1), hdmv::play_pl(1), hdmv::goto(1)]);
        // Disc start: the Top Menu title (never JumpObject out of First Play), with no menu to return to.
        assert_eq!(n.objects[0].commands[0], hdmv::mov(8, Op::Imm(0)));
        assert_eq!(n.objects[0].commands[3], hdmv::jump_title(0));
        // Top Menu: a pending return menu is cleared and entered, else the first title menu.
        assert_eq!(n.objects[1].commands, top_menu(&[], 2));
        let auto = nav(PlaybackOptions { auto_start: true, ..PlaybackOptions::default() });
        assert_eq!(auto.objects[0].commands[3], hdmv::jump_title(1));
    }

    #[test]
    fn global_stream_choice() {
        let mut l = layout();
        l.menus[0].elements.extend([
            button(600.0, 100.0, Action::SetGlobalAudio { track: 2 }),
            button(600.0, 300.0, Action::SetGlobalSubtitle { track: Some(1) }),
            button(600.0, 500.0, Action::SetGlobalSubtitle { track: None }),
        ]);
        // Title 2 has one audio track and no subtitles.
        let mut t2 = title(5);
        (t2.audio_sources, t2.subtitle_sources) = (vec![1], vec![]);
        let t = [title(5), t2];
        let tr = [MenuTraits { moving: false, has_buttons: true, intro: false, activate: None }; 2];
        let n = plan(&l, &t, &tr, PlaybackOptions::default(), &[vec![5], vec![5]]);
        // The buttons only store (never SetStream in a menu: the PS4 ignores it there).
        assert_eq!(cmds(&n, 0, 4), &[hdmv::mov(4000, Op::Imm(2))]);
        assert_eq!(cmds(&n, 0, 5), &[hdmv::mov(4001, Op::Imm(1))]);
        assert_eq!(cmds(&n, 0, 6), &[hdmv::mov(4001, Op::Imm(0xFFFF))]);
        // An entry's own choice cancels the disc-wide one.
        assert_eq!(cmds(&n, 1, 0), &[hdmv::mov(16, Op::Imm(2)), hdmv::mov(4000, Op::Imm(0))]);
        assert_eq!(cmds(&n, 1, 2), &[hdmv::mov(17, Op::Imm(0xFFFF)), hdmv::mov(4001, Op::Imm(0))]);

        // Title 1: own choice (14 commands), then the disc-wide one guarded by its track counts.
        let c = &n.objects[4].commands;
        let g = &c[14..];
        assert_eq!(g[..4], [hdmv::compare(Op::Gpr(4000), Cmp::Eq, Op::Imm(0)), hdmv::goto(24), hdmv::compare(Op::Gpr(4000), Cmp::Gt, Op::Imm(2)), hdmv::goto(24)]);
        assert_eq!((g[7], g[9]), (hdmv::set_stream_regs(Some(4000), None, true), hdmv::set_stream_regs(Some(4000), None, false)));
        assert_eq!(
            g[10..18],
            [
                hdmv::compare(Op::Gpr(4001), Cmp::Eq, Op::Imm(0xFFFF)),
                hdmv::set_stream(0),
                hdmv::compare(Op::Gpr(4001), Cmp::Eq, Op::Imm(0)),
                hdmv::goto(32),
                hdmv::compare(Op::Gpr(4001), Cmp::Gt, Op::Imm(1)),
                hdmv::goto(32),
                hdmv::compare(Op::Gpr(4001), Cmp::Ne, Op::Imm(0xFFFF)),
                hdmv::set_stream_regs(None, Some(4001), true),
            ]
        );
        assert_eq!(c[32], hdmv::play_pl_at_mark(Op::Imm(2), Op::Gpr(1)));
        // Title 2 (no settings menu): only the disc-wide choice; audio 2 and any subtitle are
        // skipped by the guards, "off" still applies.
        let c = &n.objects[5].commands;
        assert_eq!((c[2], c[3]), (hdmv::compare(Op::Gpr(4000), Cmp::Gt, Op::Imm(1)), hdmv::goto(10)));
        assert_eq!((c[10], c[11], c[13]), (hdmv::compare(Op::Gpr(4001), Cmp::Eq, Op::Imm(0xFFFF)), hdmv::set_stream(0), hdmv::goto(18)));
        assert_eq!((c[14], c[15]), (hdmv::compare(Op::Gpr(4001), Cmp::Gt, Op::Imm(0)), hdmv::goto(18)));
        assert_eq!(c[18], hdmv::play_pl_at_mark(Op::Imm(3), Op::Gpr(1)));
        // Register-form SetStream bytes: audio number in GPR4000 (0xFA0), PG number in GPR4001.
        assert_eq!(hdmv::set_stream_regs(Some(4000), None, true)[4..8], [0x8F, 0xA0, 0x40, 0x00]);
        assert_eq!(hdmv::set_stream_regs(None, Some(4001), true)[4..8], [0x00, 0x00, 0xCF, 0xA1]);
        // Without global buttons the titles keep their old commands.
        assert_eq!(nav(PlaybackOptions::default()).objects[5].commands[0], hdmv::play_pl_at_mark(Op::Imm(3), Op::Gpr(1)));
    }

    #[test]
    fn title_end_behaviour() {
        let play = hdmv::play_pl_at_mark(Op::Imm(2), Op::Gpr(1));
        let clear = hdmv::mov(1, Op::Imm(0));
        // Default: title 1 -> if play-all flag, title 2; else back to the main menu.
        let n = nav(PlaybackOptions::default());
        // Title 1 has a settings menu: its stored audio / subtitle choice is applied first (the
        // PS4 ignores SetStream in the menu, whose playlist lacks the title's streams). Both
        // skips land on the next part; title 2 has no settings menu and starts with PlayPL.
        let pre = apply_stream_choice(1, true, true);
        assert_eq!((pre.len(), pre[1], pre[11]), (14, hdmv::goto(8), hdmv::goto(14)));
        assert_eq!((pre[0], pre[10]), (hdmv::compare(Op::Gpr(16), Cmp::Eq, Op::Imm(0)), hdmv::compare(Op::Gpr(17), Cmp::Eq, Op::Imm(0))));
        // Register-form SetStream: GPR16 holds the audio number, GPR17 the PG number.
        assert_eq!((pre[5], pre[7]), (hdmv::set_stream_regs(Some(16), None, true), hdmv::set_stream_regs(Some(16), None, false)));
        assert_eq!((pre[8], pre[9], pre[13]), (hdmv::compare(Op::Gpr(17), Cmp::Eq, Op::Imm(0xFFFF)), hdmv::set_stream(0), hdmv::set_stream_regs(None, Some(17), true)));
        assert_eq!(n.objects[5].commands[0], hdmv::play_pl_at_mark(Op::Imm(3), Op::Gpr(1)));
        assert_eq!(
            n.objects[4].commands,
            [
                apply_stream_choice(1, true, true),
                vec![
                    hdmv::play_pl_at_mark(Op::Imm(2), Op::Gpr(1)),
                    clear,
                    hdmv::compare(Op::Gpr(2), Cmp::Ne, Op::Imm(1)),
                    hdmv::goto(19),
                    hdmv::jump_title(2),
                    hdmv::jump_title(0)
                ]
            ]
            .concat()
        );
        // Last title: reset flag, menu.
        assert_eq!(tail(&n, 5)[..], [hdmv::mov(2, Op::Imm(0)), hdmv::jump_title(0)]);
        let _ = play;
        // Loop, not sequential: repeat each title; play-all still advances.
        let n = nav(PlaybackOptions { loop_playback: true, ..PlaybackOptions::default() });
        assert_eq!(tail(&n, 5)[..], [hdmv::compare(Op::Gpr(2), Cmp::Ne, Op::Imm(1)), hdmv::goto(5), hdmv::jump_title(1), hdmv::jump_title(2)]);
        // Sequential: next title; the last one returns to the menu (or loops).
        let n = nav(PlaybackOptions { play_sequentially: true, ..PlaybackOptions::default() });
        assert_eq!(tail(&n, 4)[..], [hdmv::jump_title(2)]);
        assert_eq!(tail(&n, 5)[..], [hdmv::mov(2, Op::Imm(0)), hdmv::jump_title(0)]);
        let n = nav(PlaybackOptions { play_sequentially: true, loop_playback: true, ..PlaybackOptions::default() });
        assert_eq!(tail(&n, 5)[..], [hdmv::jump_title(1)]);
        // Return to the title's own menu (title 1 has the settings menu, title 2 none).
        let n = nav(PlaybackOptions { return_to_title_menu: false, ..PlaybackOptions::default() });
        // Another menu than the first title menu goes through Top Menu with GPR8 = its object.
        assert_eq!(tail(&n, 4)[3..], [hdmv::mov(8, Op::Imm(3)), hdmv::jump_title(0)]);
        assert_eq!(tail(&n, 5)[..], [hdmv::mov(2, Op::Imm(0)), hdmv::jump_title(0)]);
    }

    #[test]
    fn icon_buttons_validate_and_render() {
        let mut l = layout();
        let mut ic = button(700.0, 500.0, Action::PlayTitle { title: 1 });
        ic.content = Content::Icon { icon: "play".into(), color: "#ffffff".into() };
        l.menus[0].elements.push(ic);
        let frame = MenuFrame::square(1920, 1080);
        let t = [title(5), title(5)];
        crate::layout::validate_bd(&l, &t, frame).unwrap();
        l.menus[0].elements.last_mut().unwrap().content = Content::Icon { icon: "nope".into(), color: "#ffffff".into() };
        assert!(crate::layout::validate_bd(&l, &t, frame).is_err());
        l.menus[0].elements.last_mut().unwrap().content = Content::Icon { icon: "play".into(), color: "#ffffff".into() };
        let tr = traits(&l, &t, frame);
        let nav = plan(&l, &t, &tr, PlaybackOptions::default(), &[vec![5], vec![5]]);
        let dir = std::env::temp_dir().join(format!("bdmenu-icon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rate = BdRate { fps: (24000, 1001), fake_interlaced: false };
        let pages = render_pages(&l, &t, frame, rate, &nav, &dir, 10.0).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let ig = pages[0].igs.as_ref().unwrap();
        assert_eq!(ig.buttons.len(), 5);
    }

    #[test]
    fn highlight_of_icon_coverage_is_not_a_frame() {
        let icon = crate::icons::render_icon("home", [255; 3], 100, 100, 1.0).unwrap();
        let cov = icon_coverage(&icon);
        let rect = Rect { x0: 0, y0: 0, x1: 100, y1: 100 };
        let hl = highlight_image(rect, Some(&cov), (0, 0), [255, 0, 0], 255);
        assert_eq!(hl.get_pixel(0, 0)[3], 0, "box corner stays clear");
        assert!(hl.pixels().filter(|p| p[3] > 200).count() > 100);
    }

    #[test]
    fn rect_buttons_render_into_ig_objects() {
        let mut l = layout();
        let mut r = button(700.0, 500.0, Action::PlayTitle { title: 1 });
        r.content = Content::Rect { color: "#112233".into(), border_color: Some("#ff0000".into()), border_width: Some(3.0) };
        let before = l.menus[0].elements.len();
        l.menus[0].elements.push(r);
        let frame = MenuFrame::square(1920, 1080);
        let t = [title(5), title(5)];
        crate::layout::validate_bd(&l, &t, frame).unwrap();
        let tr = traits(&l, &t, frame);
        let nav = plan(&l, &t, &tr, PlaybackOptions::default(), &[vec![5], vec![5]]);
        let dir = std::env::temp_dir().join(format!("bdmenu-rect-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rate = BdRate { fps: (24000, 1001), fake_interlaced: false };
        let pages = render_pages(&l, &t, frame, rate, &nav, &dir, 10.0).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let ig = pages[0].igs.as_ref().unwrap();
        assert_eq!(ig.buttons.len(), 4 + 1, "the Rect button joins the {before} existing elements");
    }

    #[test]
    fn nav_overrides_and_auto_action_reach_the_ig_buttons() {
        let mut l = layout();
        for (e, id) in l.menus[0].elements.iter_mut().zip(["a", "b", "c", "d"]) {
            e.id = id.into();
        }
        l.menus[0].elements[0].auto_execute = true;
        l.menus[0].elements[3].nav = Some(NavOverride { up: Some("b".into()), down: Some("a".into()), ..Default::default() });
        let frame = MenuFrame::square(1920, 1080);
        let t = [title(5), title(5)];
        crate::layout::validate_bd(&l, &t, frame).unwrap();
        let tr = traits(&l, &t, frame);
        let nav = plan(&l, &t, &tr, PlaybackOptions::default(), &[vec![5], vec![5]]);
        let dir = std::env::temp_dir().join(format!("bdmenu-nav-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rate = BdRate { fps: (24000, 1001), fake_interlaced: false };
        let pages = render_pages(&l, &t, frame, rate, &nav, &dir, 10.0).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let ig = pages[0].igs.as_ref().unwrap();
        // SetButtonPage(1) selects id 1: "b" moved in front of the auto-action button "a".
        assert_eq!(ig.buttons.iter().map(|b| b.auto_action).collect::<Vec<_>>(), [false, true, false, false]);
        assert_eq!(ig.buttons[0].commands, nav.commands[0][1].clone().unwrap(), "id 1 runs b's commands");
        assert_eq!(ig.buttons[1].commands, nav.commands[0][0].clone().unwrap());
        // "d" (id 4): overridden up -> b (1), down -> a (2); automatic left/right stay on itself.
        assert_eq!((ig.buttons[3].up, ig.buttons[3].down, ig.buttons[3].left), (1, 2, 4));
        assert_eq!(ig.buttons[2].down, 4, "c keeps its automatic route");
    }

    #[test]
    fn page_rendering_makes_ig_objects() {
        let l = layout();
        let frame = MenuFrame::square(1920, 1080);
        let t = [title(5), title(5)];
        crate::layout::validate_bd(&l, &t, frame).unwrap();
        let tr = traits(&l, &t, frame);
        assert_eq!(tr[0], MenuTraits { moving: false, has_buttons: true, intro: false, activate: None });
        let nav = plan(&l, &t, &tr, PlaybackOptions::default(), &[vec![5], vec![5]]);
        let dir = std::env::temp_dir().join(format!("bdmenu-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rate = BdRate { fps: (24000, 1001), fake_interlaced: false };
        let pages = render_pages(&l, &t, frame, rate, &nav, &dir, 10.0).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let ig = pages[0].igs.as_ref().unwrap();
        assert_eq!(ig.buttons.len(), 4);
        assert_eq!(ig.objects.len(), 8);
        assert_eq!(ig.default_selected, None, "SetButtonPage selects the first button");
        assert_eq!(ig.frame_rate_code, 1);
        // Buttons are stacked vertically: down leads to the next, up from the first stays.
        assert_eq!((ig.buttons[0].up, ig.buttons[0].down), (1, 2));
        assert_eq!((ig.buttons[1].up, ig.buttons[1].down), (1, 3));
        assert_eq!(ig.buttons[0].commands.len(), 3);
        assert!(ig.palette[1][3] > 0 && ig.palette[0][3] == 0);
        assert_eq!(pages[0].secs, STILL_SECS);
        assert!(igs::build_sup(ig).len() > 100);
    }

    #[test]
    fn menu_less_navigation_chains_the_titles() {
        let n = plan_without_menus(3);
        assert_eq!(n.title_objects, vec![2, 3, 4]);
        assert_eq!(n.objects[0].commands, vec![hdmv::jump_title(1)]);
        assert_eq!(n.objects[2].commands, vec![hdmv::play_pl(0), hdmv::jump_title(2)]);
        assert_eq!(n.objects[4].commands, vec![hdmv::play_pl(2)], "the last title just ends");
    }
    /// "main" and "main-p2" are title pages (paging between them), "set" is a settings page; the first
    /// and the last have a decorative element that fades in.
    fn intro_layout() -> CustomLayout {
        let mut l = layout();
        l.menus.push(menu("main-p2", MenuRole::Title, None, vec![button(100.0, 100.0, Action::menu("main"))]));
        let mut fade = button(900.0, 900.0, Action::PlayAll);
        fade.action = None;
        fade.intro = vec![
            ElementKey { t: 0.0, x: 900.0, y: 900.0, w: 400.0, h: 100.0, opacity: 0.0 },
            ElementKey { t: 2.0, x: 900.0, y: 900.0, w: 400.0, h: 100.0, opacity: 1.0 },
        ];
        for i in [0, 2] {
            l.menus[i].elements.push(fade.clone());
            l.menus[i].intro_secs = Some(2.0);
        }
        l
    }

    fn intro_nav(l: &CustomLayout) -> (Vec<MenuTraits>, BdNav) {
        let t = [title(5), title(5)];
        let tr = traits(l, &t, MenuFrame::square(1920, 1080));
        let nav = plan(l, &t, &tr, PlaybackOptions::default(), &[vec![5], vec![5]]);
        (tr, nav)
    }

    #[test]
    fn intro_pages_enter_through_the_dispatcher() {
        let l = intro_layout();
        let (tr, n) = intro_nav(&l);
        assert_eq!(tr.iter().map(|t| (t.moving, t.intro)).collect::<Vec<_>>(), [(true, true), (false, false), (true, true)]);
        // 0 FP, 1 TM, 2..=4 menus, 5/6 titles, 7 dispatcher.
        assert_eq!(n.objects.len(), 8);
        assert_eq!(n.title_objects, vec![5, 6], "title numbers do not move");
        let to = |kind, index| [hdmv::mov(4, Op::Imm(kind)), hdmv::mov(5, Op::Imm(index)), hdmv::jump_object(7)];
        // Titles: mark and flag as before, then the dispatcher instead of JumpTitle.
        assert_eq!(cmds(&n, 0, 0), [&[hdmv::mov(1, Op::Imm(0)), hdmv::mov(2, Op::Imm(0))][..], &to(1, 1)].concat());
        // Settings are another menu (fresh entry), the next page of the same menu is paged.
        assert_eq!(cmds(&n, 0, 3), &to(2, 3));
        assert_eq!(cmds(&n, 2, 0), &to(3, 2));
        assert_eq!(n.objects[1].commands, top_menu(&[hdmv::mov(3, Op::Imm(0))], 2), "Top Menu always replays the intro");
        assert_eq!(
            n.objects[7].commands,
            vec![
                hdmv::mov(3, Op::Imm(0)),
                hdmv::compare(Op::Gpr(4), Cmp::Eq, Op::Imm(1)),
                hdmv::goto(6),
                hdmv::compare(Op::Gpr(4), Cmp::Eq, Op::Imm(3)),
                hdmv::mov(3, Op::Imm(1)),
                hdmv::jump_object_op(Op::Gpr(5)),
                hdmv::jump_title_op(Op::Gpr(5)),
            ]
        );
        // Intro page: remember the page, play intro + loop, or (paged) go straight to the loop.
        assert_eq!(
            n.objects[2].commands,
            vec![
                hdmv::mov(7, Op::Imm(0)),
                hdmv::set_button_page(1),
                hdmv::compare(Op::Gpr(3), Cmp::Eq, Op::Imm(1)),
                hdmv::goto(6),
                hdmv::play_pl(0),
                hdmv::goto(7),
                hdmv::mov(3, Op::Imm(0)),
                hdmv::play_pl_at_mark(Op::Imm(0), Op::Imm(1)),
                hdmv::goto(7),
            ]
        );
        // A still page without intro loops its clip.
        assert_eq!(n.objects[3].commands, vec![hdmv::set_button_page(1), hdmv::play_pl(1), hdmv::goto(1)]);
    }

    #[test]
    fn a_roots_chapter_menu_is_another_menu_not_a_page_of_it() {
        let mut l = intro_layout();
        // Root and chapter menus of a title share role and title, like the template translation makes them.
        l.menus.push(menu("root-1", MenuRole::Root, Some(1), vec![button(100.0, 100.0, Action::menu("chap-1-p1"))]));
        l.menus.push(menu("chap-1-p1", MenuRole::Root, Some(1), vec![button(100.0, 100.0, Action::menu("chap-1-p2"))]));
        l.menus.push(menu("chap-1-p2", MenuRole::Root, Some(1), vec![button(100.0, 100.0, Action::menu("root-1"))]));
        let (_, n) = intro_nav(&l);
        let to = |kind, index| [hdmv::mov(4, Op::Imm(kind)), hdmv::mov(5, Op::Imm(index)), hdmv::jump_object(10)];
        assert_eq!(cmds(&n, 3, 0), &to(2, 6), "root -> chapters: fresh entry, intro plays");
        assert_eq!(cmds(&n, 4, 0), &to(3, 7), "chapter page 1 -> 2: paged");
        assert_eq!(cmds(&n, 5, 0), &to(2, 5), "chapters -> root: fresh entry");
    }

    #[test]
    fn without_intros_the_navigation_is_unchanged() {
        let mut off = intro_layout();
        off.animations = false;
        let mut bare = intro_layout();
        for m in &mut bare.menus {
            m.intro_secs = None;
            m.elements.iter_mut().for_each(|e| e.intro.clear());
        }
        let (tr, n) = intro_nav(&off);
        assert!(tr.iter().all(|t| !t.intro));
        assert_eq!(n, intro_nav(&bare).1, "animations=false plays like a layout without animation data");
        assert_eq!(n.objects.len(), 7);
        assert_eq!(cmds(&n, 0, 0)[2], hdmv::jump_title(1));
    }

    #[test]
    fn intro_page_is_one_clip_with_the_buttons_at_the_loop_mark() {
        let l = intro_layout();
        let frame = MenuFrame::square(1920, 1080);
        let t = [title(5), title(5)];
        let (_, nav) = intro_nav(&l);
        let dir = std::env::temp_dir().join(format!("bdmenu-intro-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rate = BdRate { fps: (24000, 1001), fake_interlaced: false };
        let pages = render_pages(&l, &t, frame, rate, &nav, &dir, 10.0).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let intro = pages[0].intro.as_ref().expect("intro");
        // 2 s = 48 frames of 1001/24000 s.
        assert_eq!((intro.frames, intro.ticks), (48, 180_180));
        assert_eq!(pages[0].secs, 10.0 + intro.secs);
        assert_eq!(pages[0].igs.as_ref().unwrap().pts as u64, intro.ticks, "composition at exactly T");
        assert!(pages[0].moving && pages[2].intro.is_some() && pages[1].intro.is_none());
        assert_eq!(pages[1].igs.as_ref().unwrap().pts, 0);
        assert!(intro.sprites.iter().any(|s| !s.keys.is_empty()));
        assert!(intro.sprites.iter().all(|s| s.opacity > 0.0 || !s.keys.is_empty()));
        assert!(igs::build_sup(pages[0].igs.as_ref().unwrap()).len() <= IG_BUDGET);
        // Opt-out: same page, no intro, no extra length.
        let mut off = l.clone();
        off.animations = false;
        let (_, nav) = intro_nav(&off);
        let dir = std::env::temp_dir().join(format!("bdmenu-intro-off-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let plain = render_pages(&off, &t, frame, rate, &nav, &dir, 10.0).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(plain[0].intro.is_none() && plain[0].igs.as_ref().unwrap().pts == 0 && plain[0].secs == STILL_SECS);
    }

    #[test]
    fn oversized_display_sets_shrink_and_are_flagged_when_they_cannot() {
        // Size of the fake set by (alpha steps, crop): coarser and cropped is smaller.
        let sizes = |steps: u32| match steps {
            16 => 4000,
            4 => 1500,
            _ => 700,
        };
        let build = |steps: u32, _crop: bool| {
            Ok(IgMenu {
                width: 8,
                height: 8,
                frame_rate_code: 1,
                ui_model: 0,
                default_selected: None,
                palette: vec![[16, 128, 128, 0]; 256],
                buttons: vec![],
                objects: vec![IgObject { id: 0, width: 1, height: 1, rle: vec![0u8; sizes(steps)] }],
                pts: 0,
            })
        };
        let size = |ig: &IgMenu| igs::build_sup(ig).len();
        let full = size(&build(16, false).unwrap());
        let (ig, fits) = fit_budget(build, full + 1).unwrap();
        assert!(fits && size(&ig) == full, "within the limit: the original");
        let (ig, fits) = fit_budget(build, full - 3000).unwrap();
        assert!(fits && size(&ig) < full, "shrunk to fit");
        let (ig, fits) = fit_budget(build, 10).unwrap();
        assert!(!fits && size(&ig) == full - 3300, "nothing fits: the smallest version is kept");
    }

    #[test]
    fn cropping_keeps_the_picture_and_moves_the_object() {
        let mut a = RgbaImage::new(10, 6);
        a.put_pixel(3, 2, image::Rgba([255, 0, 0, 255]));
        a.put_pixel(5, 3, image::Rgba([255, 0, 0, 9]));
        let b = RgbaImage::new(10, 6);
        assert_eq!(opaque_bounds(&a, &b), Some((3, 2, 3, 2)));
        assert_eq!(opaque_bounds(&b, &b), None);
        let p = Pending { rect: Rect { x0: 100, y0: 50, x1: 110, y1: 56 }, selected: a, activated: b, element: 0 };
        let uncropped = ig_set(std::slice::from_ref(&p), 16, false, "m").unwrap();
        let cropped = ig_set(std::slice::from_ref(&p), 16, true, "m").unwrap();
        assert_eq!(cropped.rects[0], Rect { x0: 103, y0: 52, x1: 106, y1: 54 });
        assert_eq!(uncropped.rects[0], p.rect);
        assert_eq!((cropped.objects[0].width, cropped.objects[0].height), (3, 2));
    }

    #[test]
    fn rotated_text_and_rect_buttons_render_into_bd_igs() {
        let mut l = layout();
        let mut tbtn = button(400.0, 200.0, Action::PlayTitle { title: 1 });
        tbtn.w = 320.0;
        tbtn.h = 80.0;
        tbtn.rotation = 45.0;
        let mut rbtn = button(1100.0, 400.0, Action::PlayAll);
        rbtn.w = 240.0;
        rbtn.h = 80.0;
        rbtn.rotation = 30.0;
        rbtn.content = Content::Rect { color: "#224466".into(), border_color: Some("#FFFFFF".into()), border_width: Some(4.0) };
        l.menus[0].elements = vec![tbtn.clone(), rbtn.clone()];

        let frame = MenuFrame::square(1920, 1080);
        let t = [title(5), title(5)];
        crate::layout::validate_bd(&l, &t, frame).unwrap();

        let rect_t = bd_button_rect(&tbtn, l.canvas, frame).unwrap();
        assert!(rect_t.y0 < 200 && rect_t.y1 > 280, "BD button rect expands for 45° rotation: {rect_t:?}");

        let tr = traits(&l, &t, frame);
        let nav = plan(&l, &t, &tr, PlaybackOptions::default(), &[vec![5], vec![5]]);
        let dir = std::env::temp_dir().join(format!("bdmenu-rot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rate = BdRate { fps: (24000, 1001), fake_interlaced: false };
        let pages = render_pages(&l, &t, frame, rate, &nav, &dir, 10.0).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        let ig = pages[0].igs.as_ref().unwrap();
        assert_eq!(ig.buttons.len(), 2);
        assert_eq!((ig.buttons[0].x as u32, ig.buttons[0].y as u32), (rect_t.x0, rect_t.y0));
        assert!(igs::build_sup(ig).len() > 100);

        // Two rotated BD buttons that overlap in rotated AABB must fail validate_bd.
        let mut b2 = tbtn.clone();
        b2.y = 330.0;
        l.menus[0].elements.push(b2);
        let err = crate::layout::validate_bd(&l, &t, frame).unwrap_err().0.join("\n");
        assert!(err.contains("overlaps"), "{err}");
    }

    #[test]
    fn after_playback_per_entry() {
        let l = layout();
        let t = [title(5), title(5)];
        let tr = [MenuTraits { moving: false, has_buttons: true, intro: false, activate: None }, MenuTraits { moving: true, has_buttons: true, intro: false, activate: None }];
        let run = |after: &[AfterPlayback], groups: &[Vec<usize>]| plan_with_after(&l, &t, &tr, PlaybackOptions::default(), groups, after);
        let one = [vec![5], vec![5]];
        use AfterPlayback::*;
        // Missing / Default entries are today's navigation.
        assert_eq!(run(&[Default, Default], &one), nav(PlaybackOptions::default()));
        assert_eq!(run(&[], &one), nav(PlaybackOptions::default()));
        // Loop wins over Play All: no FLAG test, straight back to the entry's first file.
        let n = run(&[Loop, Loop], &one);
        assert_eq!((tail(&n, 4), tail(&n, 5)), (&[hdmv::jump_title(1)][..], &[hdmv::jump_title(2)][..]));
        // Next: the following entry; the last one goes to its main menu (Top Menu, GPR8 = 0).
        let n = run(&[Next, Next], &one);
        assert_eq!(tail(&n, 4), [hdmv::jump_title(2)]);
        assert_eq!(tail(&n, 5), [hdmv::mov(2, Op::Imm(0)), hdmv::jump_title(0)]);
        // MainMenu / TitleMenu: Play All (FLAG) still advances, else the menu.
        let n = run(&[MainMenu, MainMenu], &one);
        assert_eq!(tail(&n, 4)[0], hdmv::compare(Op::Gpr(2), Cmp::Ne, Op::Imm(1)));
        assert_eq!(tail(&n, 4)[2..], [hdmv::jump_title(2), hdmv::jump_title(0)]);
        assert_eq!(tail(&n, 5), [hdmv::mov(2, Op::Imm(0)), hdmv::jump_title(0)]);
        // Entry 1 has its own (settings) menu, object 3; entry 2 none -> main menu.
        let n = run(&[TitleMenu, TitleMenu], &one);
        assert_eq!(tail(&n, 4)[2..], [hdmv::jump_title(2), hdmv::mov(8, Op::Imm(3)), hdmv::jump_title(0)]);
        assert_eq!(tail(&n, 5), [hdmv::mov(2, Op::Imm(0)), hdmv::jump_title(0)]);
        // Merged entry [a, b]: a still chains to b, only b ends with the entry's action.
        let n = run(&[Loop, Default], &[vec![2, 3], vec![5]]);
        assert_eq!(tail(&n, 4), [hdmv::jump_title(2)]);
        assert_eq!(tail(&n, 5), [hdmv::jump_title(1)]);
        assert_eq!(run(&[Next], &[vec![2, 3], vec![5]]).objects[5].commands.last(), Some(&hdmv::jump_title(3)));
        // Movie titles never use JumpObject, whatever the end action.
        let is_jump_object = |c: &Command| c[0] & 0x1F == 0x01 && c[1] & 0x0F == 0;
        for a in [Default, Next, MainMenu, TitleMenu, Loop] {
            let n = run(&[a, a], &one);
            assert!(n.title_objects.iter().all(|&o| !n.objects[o as usize].commands.iter().any(is_jump_object)), "{a:?}");
        }
    }

    #[test]
    fn once_activate_runs_the_start_button_after_the_clip() {
        let mut l = layout();
        l.menus[0].play_mode = Some(MenuPlayMode::OnceActivate);
        l.menus[0].elements[0].auto_execute = true;
        let t = [title(5), title(5)];
        let frame = MenuFrame::square(1920, 1080);
        let tr = traits(&l, &t, frame);
        assert_eq!((tr[0].activate, tr[1].activate), (Some(1), None), "first button that is not auto-execute");
        let n = plan(&l, &t, &tr, PlaybackOptions::default(), &[vec![5], vec![5]]);
        let start = cmds(&n, 0, 1).to_vec();
        assert_eq!(n.objects[2].commands, [vec![hdmv::set_button_page(1), hdmv::play_pl(0)], start, vec![hdmv::goto(1)]].concat());
        assert_eq!(n.objects[3].commands, [hdmv::set_button_page(1), hdmv::play_pl(1), hdmv::goto(1)], "loop menus unchanged");

        // Intro page: both the fresh (intro) and the paged play fall into the start commands.
        let mut l = intro_layout();
        l.menus[0].play_mode = Some(MenuPlayMode::OnceActivate);
        let tr = traits(&l, &t, frame);
        let n = plan(&l, &t, &tr, PlaybackOptions::default(), &[vec![5], vec![5]]);
        let start = cmds(&n, 0, 0).to_vec();
        let c = &n.objects[2].commands;
        let at = 2u32; // mov PAGE, SetButtonPage
        assert_eq!(c[at as usize + 3], hdmv::goto(at + 6));
        assert_eq!(c[at as usize + 6..c.len() - 1], start[..]);
        assert_eq!(c.last(), Some(&hdmv::goto(at + 5)));
    }

    #[test]
    fn play_modes_set_the_clip_length_and_still() {
        let t = [title(5), title(5)];
        let frame = MenuFrame::square(1920, 1080);
        let rate = BdRate { fps: (24000, 1001), fake_interlaced: false };
        let dir = std::env::temp_dir().join(format!("bdmenu-mode-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let page = |mode: Option<MenuPlayMode>, moving: bool| {
            let mut l = layout();
            l.menus[0].play_mode = mode;
            l.menus[0].timeout_secs = Some(3.0);
            if moving {
                l.menus[0].audio = MenuSound::File { path: "x.ac3".into() };
            }
            let nav = plan(&l, &t, &traits(&l, &t, frame), PlaybackOptions::default(), &[vec![5], vec![5]]);
            let p = &render_pages(&l, &t, frame, rate, &nav, &dir, 10.0).unwrap()[0];
            (p.moving, p.still, p.secs)
        };
        use MenuPlayMode::*;
        assert_eq!(page(None, false), (false, true, STILL_SECS));
        assert_eq!(page(Some(Once), false), (false, true, STILL_SECS));
        assert_eq!(page(Some(OnceActivate), false), (false, false, 3.0), "the hold is the clip, never an infinite still");
        assert_eq!(page(None, true), (true, false, 10.0));
        assert_eq!(page(Some(Once), true), (true, true, 10.0), "once: infinite still at the clip end");
        assert_eq!(page(Some(OnceActivate), true), (true, false, 13.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn indicator(x: f64, y: f64, target: &str) -> Element {
        let mut e = button(x, y, Action::PlayAll);
        (e.action, e.w, e.h, e.indicator_for) = (None, 60.0, 60.0, Some(target.into()));
        e.content = Content::Icon { icon: "play".into(), color: "#ffffff".into() };
        e
    }

    #[test]
    fn indicators_join_the_button_highlight_only() {
        let mut l = layout();
        for (e, id) in l.menus[0].elements.iter_mut().zip(["a", "b", "c", "d"]) {
            e.id = id.into();
        }
        l.menus[0].elements.push(indicator(20.0, 120.0, "a"));
        // Would overlap button "c" (y 500..600): left out.
        l.menus[0].elements.push(indicator(100.0, 450.0, "b"));
        let t = [title(5), title(5)];
        let frame = MenuFrame::square(1920, 1080);
        let rate = BdRate { fps: (24000, 1001), fake_interlaced: false };
        let nav = plan(&l, &t, &traits(&l, &t, frame), PlaybackOptions::default(), &[vec![5], vec![5]]);
        let dir = std::env::temp_dir().join(format!("bdmenu-ind-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let page = render_pages(&l, &t, frame, rate, &nav, &dir, 10.0).unwrap().remove(0);
        let MenuLayer::Image(png) = &page.media.layers[0] else { panic!("image layer") };
        let bg = image::open(png).unwrap().to_rgba8();
        let _ = std::fs::remove_dir_all(&dir);
        assert!((20..80).all(|x| (120..180).all(|y| bg.get_pixel(x, y)[3] == 0)), "indicator not in the picture");
        let ig = page.igs.unwrap();
        assert_eq!(ig.buttons.len(), 4, "indicators are no buttons");
        let (b, o) = (&ig.buttons[0], &ig.objects[0]);
        assert_eq!((b.x, b.y, o.width, o.height), (20, 100, 480, 100), "union of button and indicator");
        assert_eq!((ig.buttons[1].x, ig.buttons[1].y, ig.objects[2].width), (100, 300, 400));
        assert!(page.warnings.iter().any(|w| w.contains("overlap")), "{:?}", page.warnings);
    }

    #[test]
    fn merged_indicator_is_drawn_in_the_button_colours() {
        let l = layout();
        let mut m = l.menus[0].clone();
        m.elements[0].id = "a".into();
        let rect = Rect { x0: 100, y0: 100, x1: 200, y1: 150 };
        let mut pending = vec![Pending { rect, selected: RgbaImage::new(100, 50), activated: RgbaImage::new(100, 50), element: 0 }];
        let mut cov = menu::Coverage::new(20, 20);
        cov.data.fill(1.0);
        let ind = Rect { x0: 60, y0: 110, x1: 80, y1: 130 };
        let mut warnings = Vec::new();
        merge_indicators(&l, &m, &mut pending, vec![("a", ind, Some((cov, 60, 110)), (60, 110)), ("zz", ind, None, (0, 0))], 255, &mut warnings);
        let p = &pending[0];
        assert_eq!(p.rect, Rect { x0: 60, y0: 100, x1: 200, y1: 150 });
        let (hl, sel) = button_colors(&l, &m.elements[0]);
        assert_eq!(p.selected.dimensions(), (140, 50));
        assert_eq!(p.selected.get_pixel(5, 15).0, [hl[0], hl[1], hl[2], 255]);
        assert_eq!(p.activated.get_pixel(5, 15).0, [sel[0], sel[1], sel[2], 255]);
        assert_eq!(p.selected.get_pixel(30, 40)[3], 0, "the button's own picture stays");
        assert_eq!(warnings.len(), 1, "unknown button");
    }

    fn popup(chapters: usize, audio: &[&str], subs: &[&str]) -> Option<IgMenu> {
        let (audio, subs): (Vec<String>, Vec<String>) = (audio.iter().map(|s| s.to_string()).collect(), subs.iter().map(|s| s.to_string()).collect());
        let rate = BdRate { fps: (24000, 1001), fake_interlaced: false };
        popup_menu(&layout(), &PopupSpec { frame: MenuFrame::square(1920, 1080), rate, chapters, audio: &audio, subs: &subs, off: "Off" })
    }

    #[test]
    fn popup_menu_offers_chapters_and_tracks() {
        assert!(popup(1, &["eng"], &[]).is_none(), "nothing to choose");
        let ig = popup(12, &["English", "Deutsch"], &["English"]).unwrap();
        assert_eq!((ig.ui_model, ig.default_selected, ig.width, ig.height, ig.frame_rate_code), (1, Some(1), 1920, 1080, 1));
        // 12 chapters (two columns of 8 + 4), 2 audio, off + 1 subtitle.
        assert_eq!(ig.buttons.len(), 16);
        assert_eq!(ig.objects.len(), 3 * 16);
        assert_eq!(ig.buttons[3].commands, vec![hdmv::link_mk(3)]);
        let audio2 = &ig.buttons[13].commands;
        assert_eq!((audio2.len(), audio2[3], audio2[5]), (6, hdmv::set_stream(hdmv::audio_stream(2) | hdmv::PG_DISPLAY), hdmv::set_stream(hdmv::audio_stream(2))));
        assert_eq!(ig.buttons[14].commands, vec![hdmv::set_stream(0)]);
        assert_eq!(ig.buttons[15].commands, vec![hdmv::set_stream(hdmv::pg_stream_on(1))]);
        for b in &ig.buttons {
            assert!(!b.auto_action && (b.normal, b.selected, b.activated) == (3 * (b.id - 1), 3 * (b.id - 1) + 1, 3 * (b.id - 1) + 2));
            for n in [b.up, b.down, b.left, b.right] {
                assert!((1..=16).contains(&n), "neighbour {n} of button {}", b.id);
            }
            let o = &ig.objects[b.normal as usize];
            assert!(b.x as u32 + o.width as u32 <= 1920 && b.y as u32 + o.height as u32 <= 1080);
        }
        // Chapter 1 goes down to chapter 2 and right to chapter 9 (second column).
        assert_eq!((ig.buttons[0].down, ig.buttons[0].right), (2, 9));
        // Normal pictures carry the panel (index 1) and glyph pixels of the normal colour range only.
        let px = crate::subpic::decode_pgs_rle(&ig.objects[0].rle, ig.objects[0].width as u32, ig.objects[0].height as u32);
        assert!(px.contains(&1) && px.iter().any(|&p| p > 1) && px.iter().all(|&p| (1..=9).contains(&p)));
        // The set fits the 1 MiB IG buffer with room to spare.
        let sup = igs::build_timed_sup(&ig, &[1]);
        assert!(sup.len() < 256 * 1024, "{} bytes", sup.len());
        println!("pop-up display set: {} bytes", sup.len());
        // Many chapters are capped at one page.
        assert_eq!(popup(99, &["a"], &[]).unwrap().buttons.len(), POPUP_CHAPTER_COLS * POPUP_ROWS);
    }

    #[test]
    fn popup_sets_repeat_after_marks_and_every_30_s() {
        let s = |t: f64| (t * 90_000.0) as u32;
        assert_eq!(popup_starts(&[0.0, 10.0, 100.0], 125.0), vec![1, s(11.0), s(41.0), s(71.0), s(101.0)]);
        // Marks too close to the end or to each other add nothing.
        assert_eq!(popup_starts(&[0.0, 5.0, 5.5, 19.5], 20.0), vec![1, s(6.0)]);
    }
}
