//! Blu-ray Interactive Graphics (IGS) segment writer: ICS (one page, one BOG per button), PDS,
//! ODS and END, in the `.sup` layout (13-byte `PG` header per segment) that [`crate::bd_mux`]
//! copies into the clip. Field layouts follow libbluray's `ig_decode.c`.

/// One HDMV navigation command (12 bytes, see `hdmv.rs`).
pub type Command = [u8; 12];

/// RLE-coded palette image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IgObject {
    pub id: u16,
    pub width: u16,
    pub height: u16,
    pub rle: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IgButton {
    pub id: u16,
    pub x: u16,
    pub y: u16,
    /// Neighbours; a button's own id means "stay".
    pub up: u16,
    pub down: u16,
    pub left: u16,
    pub right: u16,
    /// Object of the normal state; 0xFFFF = none (the menu video shows the button).
    pub normal: u16,
    pub selected: u16,
    pub activated: u16,
    /// `auto_action_flag`: the commands run as soon as the button is selected.
    pub auto_action: bool,
    pub commands: Vec<Command>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IgMenu {
    pub width: u16,
    pub height: u16,
    /// Frame-rate code of the video (BD: 1 = 24000/1001, 2 = 24, 3 = 25, 4 = 30000/1001, 6 = 50, 7 = 60000/1001).
    pub frame_rate_code: u8,
    /// `user_interface_model`: 0 = always on (menu clips), 1 = pop-up (title clips, opened with the
    /// remote's pop-up key).
    pub ui_model: u8,
    /// Button selected on entry; `None` = 0xFFFF (take it from PSR10, survives menu loops).
    pub default_selected: Option<u16>,
    /// 256 entries of `[Y, Cr, Cb, alpha]`.
    pub palette: Vec<[u8; 4]>,
    pub buttons: Vec<IgButton>,
    pub objects: Vec<IgObject>,
    /// PTS (90 kHz) of the segments; ODS/PDS are decoded before it.
    pub pts: u32,
}

/// Run-length encodes `w × h` palette indices (inverse of `subpic::decode_pgs_rle`).
pub fn rle_encode(px: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for line in px.chunks(w).take(h) {
        let mut i = 0;
        while i < line.len() {
            let c = line[i];
            let mut n = 1;
            while i + n < line.len() && line[i + n] == c && n < 16383 {
                n += 1;
            }
            i += n;
            match (c, n) {
                (0, 1..=63) => out.extend([0, n as u8]),
                (0, _) => out.extend([0, 0x40 | (n >> 8) as u8, n as u8]),
                (_, 1) => out.push(c),
                (_, 2) => out.extend([c, c]),
                (_, 3..=63) => out.extend([0, 0x80 | n as u8, c]),
                _ => out.extend([0, 0xC0 | (n >> 8) as u8, n as u8, c]),
            }
        }
        out.extend([0, 0]);
    }
    out
}

/// BT.709 limited-range `[Y, Cr, Cb]` of an sRGB colour.
pub fn rgb_to_ycrcb(r: u8, g: u8, b: u8) -> [u8; 3] {
    let (r, g, b) = (r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0);
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let cb = (b - y) / 1.8556;
    let cr = (r - y) / 1.5748;
    let q = |v: f64| v.round().clamp(0.0, 255.0) as u8;
    [q(16.0 + 219.0 * y), q(128.0 + 224.0 * cr), q(128.0 + 224.0 * cb)]
}

/// One `.sup` segment; `dts` 0 = none. Payloads over 64 KiB must be split by the caller (objects:
/// [`ods_segments`]); a truncated length would desync every following segment.
pub(crate) fn segment(pts: u32, dts: u32, ty: u8, payload: &[u8]) -> Vec<u8> {
    assert!(payload.len() <= 0xFFFF, "segment 0x{ty:02X} payload of {} bytes exceeds 65535", payload.len());
    let mut s = Vec::with_capacity(13 + payload.len());
    s.extend(b"PG");
    s.extend(pts.to_be_bytes());
    s.extend(dts.to_be_bytes());
    s.push(ty);
    s.extend((payload.len() as u16).to_be_bytes());
    s.extend(payload);
    s
}

/// ODS segments of `o`, fragmented at the 64 KiB segment limit; every fragment carries the same stamps.
pub(crate) fn ods_segments(pts: u32, dts: u32, o: &IgObject) -> Vec<Vec<u8>> {
    // First fragment: id, version, sequence flag, u24 length (data + 4), w, h, data.
    const MAX: usize = 65535;
    let mut out = Vec::new();
    let total = o.rle.len() + 4;
    let first_room = MAX - 7 - 4;
    let (head, mut rest) = o.rle.split_at(o.rle.len().min(first_room));
    let mut p = Vec::new();
    p.extend(o.id.to_be_bytes());
    p.push(0);
    p.push(if rest.is_empty() { 0xC0 } else { 0x80 });
    p.extend(&(total as u32).to_be_bytes()[1..]);
    p.extend(o.width.to_be_bytes());
    p.extend(o.height.to_be_bytes());
    p.extend(head);
    out.push(segment(pts, dts, 0x15, &p));
    while !rest.is_empty() {
        let (chunk, r) = rest.split_at(rest.len().min(MAX - 4));
        rest = r;
        let mut p = Vec::new();
        p.extend(o.id.to_be_bytes());
        p.push(0);
        p.push(if rest.is_empty() { 0x40 } else { 0x00 });
        p.extend(chunk);
        out.push(segment(pts, dts, 0x15, &p));
    }
    out
}

/// `state`: composition_state, 0x80 epoch start, 0x40 acquisition point.
fn ics_payload(m: &IgMenu, state: u8) -> Vec<u8> {
    let mut page = Vec::new();
    page.push(0); // page id
    page.push(0); // version
    page.extend(0u64.to_be_bytes()); // uo mask
    page.extend([0, 0, 0, 0]); // in / out effects: no windows, no effects
    page.push(0); // animation frame rate
    page.extend(m.default_selected.unwrap_or(0xFFFF).to_be_bytes());
    page.extend(0xFFFFu16.to_be_bytes()); // default activated
    page.push(0); // palette id
    page.push(m.buttons.len() as u8); // one BOG per button
    for b in &m.buttons {
        page.extend(b.id.to_be_bytes()); // default valid button of the BOG
        page.push(1);
        page.extend(b.id.to_be_bytes());
        page.extend(b.id.to_be_bytes()); // numeric select value
        page.push(if b.auto_action { 0x80 } else { 0 }); // auto_action_flag (1 bit) + 7 reserved
        page.extend(b.x.to_be_bytes());
        page.extend(b.y.to_be_bytes());
        for n in [b.up, b.down, b.left, b.right] {
            page.extend(n.to_be_bytes());
        }
        page.extend(b.normal.to_be_bytes()); // normal: start / end object, no repeat
        page.extend(b.normal.to_be_bytes());
        page.push(0);
        page.push(0xFF); // selected sound
        page.extend(b.selected.to_be_bytes());
        page.extend(b.selected.to_be_bytes());
        page.push(0);
        page.push(0xFF); // activated sound
        page.extend(b.activated.to_be_bytes());
        page.extend(b.activated.to_be_bytes());
        page.extend((b.commands.len() as u16).to_be_bytes());
        for c in &b.commands {
            page.extend(c);
        }
    }
    // interactive_composition: stream_model (bit 7, 0 = multiplexed), ui_model (bit 6), 6 reserved
    // bits; stream_model 0 is followed by the two 33-bit time-out PTS fields, each behind 7
    // reserved bits (0 = none). libbluray `_decode_interactive_composition`.
    let mut ic = vec![0u8; 11];
    ic[0] = (m.ui_model & 1) << 6;
    ic.extend([0, 0, 0]); // user_time_out_duration
    ic.push(1); // pages
    ic.extend(page);
    let mut p = Vec::new();
    p.extend(m.width.to_be_bytes());
    p.extend(m.height.to_be_bytes());
    p.push(m.frame_rate_code << 4);
    p.extend(0u16.to_be_bytes()); // composition number
    p.push(state);
    p.push(0xC0); // first and last in sequence
    p.extend(&(ic.len() as u32).to_be_bytes()[1..]);
    p.extend(ic);
    p
}

fn pds_payload(m: &IgMenu) -> Vec<u8> {
    let mut pds = vec![0, 0];
    for (i, e) in m.palette.iter().enumerate().take(256) {
        pds.push(i as u8);
        pds.extend(e);
    }
    pds
}

/// The whole `.sup`: ICS, PDS, one ODS group per object, END.
pub fn build_sup(m: &IgMenu) -> Vec<u8> {
    let mut out = segment(m.pts, 0, 0x18, &ics_payload(m, 0x80));
    out.extend(segment(m.pts, 0, 0x14, &pds_payload(m)));
    for o in &m.objects {
        for s in ods_segments(m.pts, 0, o) {
            out.extend(s);
        }
    }
    out.extend(segment(m.pts, 0, 0x80, &[]));
    out
}

/// IG decoder model (BD-ROM graphics): objects decode at Rd = 64 Mbit/s (8 Mpixel/s of 8-bit
/// indices), the graphics plane is written at Rc = 128 Mbit/s (16 Mpixel/s).
const IG_DECODE_PX: u64 = 8_000_000;
const IG_PLANE_PX: u64 = 16_000_000;

/// 90 kHz ticks to process `px` pixels at `rate` pixels/s (rounded up).
fn ticks(px: u64, rate: u64) -> u32 {
    (px * 90_000).div_ceil(rate) as u32
}

/// `.sup` of a menu multiplexed into a playing title (the pop-up): one display set per entry of
/// `starts` (90 kHz, ascending, > 0 since a DTS of 0 means "none" in the `.sup` header). The first
/// is the epoch start, the others are acquisition points with the same composition, so a player
/// that jumped into the clip (its IG decoder starts empty) picks the menu up again. Unlike
/// [`build_sup`] the stamps follow the decoder model: the ICS and PDS are decoded at the start,
/// the objects one after another at Rd, and the composition is valid (ICS PTS) once the last one is
/// decoded and the plane is cleared. `m.pts` is not used. A start inside the previous set's decode
/// window is skipped.
pub fn build_timed_sup(m: &IgMenu, starts: &[u32]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut busy_until = 0u32;
    for &s in starts {
        if s == 0 || (!out.is_empty() && s <= busy_until) {
            continue;
        }
        let mut t = s;
        let mut ods = Vec::new();
        for o in &m.objects {
            let end = t + ticks(o.width as u64 * o.height as u64, IG_DECODE_PX);
            ods.extend(ods_segments(end, t, o).concat());
            t = end;
        }
        let valid = t + ticks(m.width as u64 * m.height as u64, IG_PLANE_PX);
        out.extend(segment(valid, s, 0x18, &ics_payload(m, if busy_until == 0 { 0x80 } else { 0x40 })));
        out.extend(segment(s, 0, 0x14, &pds_payload(m)));
        out.extend(ods);
        out.extend(segment(t, 0, 0x80, &[]));
        busy_until = valid;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subpic::decode_pgs_rle;

    #[test]
    fn rle_round_trip() {
        let (w, h) = (300usize, 4usize);
        let mut px = vec![0u8; w * h];
        for (i, p) in px.iter_mut().enumerate() {
            *p = match (i % w, i / w) {
                (0..=9, _) => 5,
                (10..=11, _) => 7,
                (12, _) => 9,
                (20..=99, 1) => 3,
                (100..=299, 2) => 4,
                _ => 0,
            };
        }
        assert_eq!(decode_pgs_rle(&rle_encode(&px, w, h), w as u32, h as u32), px);
    }

    #[test]
    fn long_runs_use_the_14_bit_form() {
        let px = vec![0u8; 20_000];
        let rle = rle_encode(&px, 20_000, 1);
        assert_eq!(rle, vec![0, 0x40 | (16383 >> 8) as u8, (16383 & 0xFF) as u8, 0, 0x40 | (3617 >> 8) as u8, (3617 & 0xFF) as u8, 0, 0]);
        assert_eq!(decode_pgs_rle(&rle, 20_000, 1), px);
    }

    fn menu() -> IgMenu {
        IgMenu {
            width: 1920,
            height: 1080,
            frame_rate_code: 1,
            ui_model: 0,
            default_selected: Some(1),
            palette: vec![[16, 128, 128, 0], [235, 128, 128, 255]],
            buttons: vec![
                IgButton { id: 1, x: 100, y: 100, up: 1, down: 2, left: 1, right: 1, normal: 0xFFFF, selected: 1, activated: 1, auto_action: false, commands: vec![[0; 12]] },
                IgButton { id: 2, x: 100, y: 300, up: 1, down: 2, left: 2, right: 2, normal: 0xFFFF, selected: 1, activated: 1, auto_action: true, commands: vec![] },
            ],
            objects: vec![IgObject { id: 1, width: 4, height: 2, rle: rle_encode(&[1; 8], 4, 2) }],
            pts: 90_000,
        }
    }

    /// Splits a `.sup` into `(type, payload)`, checking every header.
    fn parse(sup: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut v = Vec::new();
        let mut i = 0;
        while i < sup.len() {
            assert_eq!(&sup[i..i + 2], b"PG");
            let len = u16::from_be_bytes([sup[i + 11], sup[i + 12]]) as usize;
            v.push((sup[i + 10], sup[i + 13..i + 13 + len].to_vec()));
            i += 13 + len;
        }
        v
    }

    #[test]
    fn segment_order_and_lengths() {
        let segs = parse(&build_sup(&menu()));
        assert_eq!(segs.iter().map(|s| s.0).collect::<Vec<_>>(), vec![0x18, 0x14, 0x15, 0x80]);
        let ics = &segs[0].1;
        assert_eq!(&ics[..5], &[0x07, 0x80, 0x04, 0x38, 0x10]);
        let ic_len = u32::from_be_bytes([0, ics[9], ics[10], ics[11]]) as usize;
        assert_eq!(ics.len(), 12 + ic_len);
        // PDS: id, version, 2 entries of 5 bytes.
        assert_eq!(segs[1].1.len(), 2 + 10);
        // ODS: id, version, flags, u24 length = data + 4, w, h.
        let ods = &segs[2].1;
        assert_eq!(ods[3], 0xC0);
        assert_eq!(u32::from_be_bytes([0, ods[4], ods[5], ods[6]]) as usize, ods.len() - 7);
        assert_eq!(&ods[7..11], &[0, 4, 0, 2]);
    }

    #[test]
    fn auto_action_flag_is_per_button() {
        let segs = parse(&build_sup(&menu()));
        let ics = &segs[0].1;
        // 12-byte composition header, 15 bytes interactive_composition, 21 bytes page header.
        let mut i = 12 + 15 + 21;
        let mut found = Vec::new();
        for _ in 0..ics[i - 1] {
            assert_eq!(ics[i + 2], 1, "one button per BOG");
            i += 3;
            let id = u16::from_be_bytes([ics[i], ics[i + 1]]);
            found.push((id, ics[i + 4], u16::from_be_bytes([ics[i + 9], ics[i + 10]])));
            let cmds = u16::from_be_bytes([ics[i + 33], ics[i + 34]]) as usize;
            i += 35 + 12 * cmds;
        }
        assert_eq!(i, ics.len());
        // (id, auto_action_flag byte, up neighbour)
        assert_eq!(found, [(1, 0x00, 1), (2, 0x80, 1)]);
    }

    #[test]
    fn big_objects_are_fragmented() {
        let mut m = menu();
        m.objects[0].rle = vec![1; 150_000];
        let segs = parse(&build_sup(&m));
        let ods: Vec<_> = segs.iter().filter(|s| s.0 == 0x15).collect();
        assert_eq!(ods.len(), 3);
        assert_eq!(ods[0].1[3], 0x80);
        assert_eq!(ods[1].1[3], 0x00);
        assert_eq!(ods[2].1[3], 0x40);
        assert_eq!(ods.iter().map(|s| s.1.len()).sum::<usize>(), 150_000 + 11 + 4 + 4);
    }

    #[test]
    fn ui_model_bit() {
        let mut m = menu();
        // 12-byte composition header (state at 7, 24-bit IC length at 9), then IC byte 0.
        assert_eq!(parse(&build_sup(&m))[0].1[7], 0x80);
        assert_eq!(parse(&build_sup(&m))[0].1[12], 0x00);
        m.ui_model = 1;
        let ics = &parse(&build_sup(&m))[0].1;
        assert_eq!(ics[12], 0x40, "stream_model 0, ui_model 1");
        // The two time-out PTS fields of stream_model 0 stay (10 zero bytes), then user_time_out_duration.
        assert_eq!(&ics[13..23], &[0; 10]);
        assert_eq!(ics[26], 1, "one page");
    }

    #[test]
    fn timed_sets_follow_the_decoder_model() {
        let mut m = menu();
        m.ui_model = 1;
        m.objects.push(IgObject { id: 2, width: 800, height: 100, rle: rle_encode(&[1; 80_000], 800, 100) });
        let sup = build_timed_sup(&m, &[1, 100, 900_000]);
        crate::bd_mux::validate_sup(&sup).unwrap();
        // (type, pts, dts, payload)
        let mut segs = Vec::new();
        let mut i = 0;
        while i < sup.len() {
            let n = |at: usize| u32::from_be_bytes(sup[i + at..i + at + 4].try_into().unwrap());
            let len = u16::from_be_bytes([sup[i + 11], sup[i + 12]]) as usize;
            segs.push((sup[i + 10], n(2), n(6), sup[i + 13..i + 13 + len].to_vec()));
            i += 13 + len;
        }
        // `100` lies inside the first set's decode window: two sets, epoch start + acquisition point.
        let ics: Vec<_> = segs.iter().filter(|s| s.0 == 0x18).collect();
        assert_eq!(ics.iter().map(|s| (s.2, s.3[7])).collect::<Vec<_>>(), [(1, 0x80), (900_000, 0x40)]);
        // First set: ICS, PDS, ODS (id 1: 8 px, id 2: 80 000 px = 900 ticks), END; DTS never falls.
        let first: Vec<_> = segs.iter().take_while(|s| s.2 < 900_000 && s.1 < 900_000).collect();
        assert_eq!(first.iter().map(|s| s.0).collect::<Vec<_>>(), [0x18, 0x14, 0x15, 0x15, 0x80]);
        let dts = |s: &(u8, u32, u32, Vec<u8>)| if s.2 == 0 { s.1 } else { s.2 };
        assert!(segs.windows(2).all(|w| dts(&w[1]) >= dts(&w[0])));
        let (o1, o2) = (first[2], first[3]);
        assert_eq!((o1.2, o1.1), (1, 2));
        assert_eq!((o2.2, o2.1), (2, 902));
        // Valid once the last object is decoded and the 1920x1080 plane is written (11 664 ticks).
        assert_eq!(first[0].1, 902 + 11_664);
        assert_eq!(first[4].1, 902);
    }

    #[test]
    fn colour_conversion() {
        assert_eq!(rgb_to_ycrcb(0, 0, 0), [16, 128, 128]);
        assert_eq!(rgb_to_ycrcb(255, 255, 255), [235, 128, 128]);
    }
}
