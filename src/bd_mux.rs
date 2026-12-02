//! Origin: derived from tsMuxer 2.7.0 (Apache-2.0, justdan96/tsMuxer); see THIRD_PARTY_NOTICES.md.
//! Native BDAV muxer: H.264 + audio + PGS/IGS of one title or menu into an `.m2ts` with its clip
//! and playlist files. Replaces tsMuxeR 2.7.0 (Apache-2.0; derived from its scheduling, see
//! STATUS.md): access units are written in DTS order, with a PCR packet (PID 0x1001) every few
//! thousand ticks of 90 kHz, PAT/PMT alongside and a SIT about once a second; the 27 MHz arrival
//! time stamps (ATS) are interpolated between PCR packets. The PCR starts 500 ms before the first
//! picture's PTS (tsMuxeR sent a PCR every 7000 ticks, here it is at least every 3000).
//!
//! ffmpeg is the demuxer: it copies the title's `.mkv` into an MPEG-TS pipe (one PES per picture
//! or audio frame, LPCM as `pcm_bluray`), this module re-packetises that. Video timestamps are
//! regenerated on the exact frame grid (ffmpeg's come from millisecond Matroska stamps).
//!
//! Video NAL units pass through as ffmpeg's `h264_mp4toannexb` writes them (SPS/PPS before every
//! IDR). x264 and NVENC with the BD options already emit the Blu-ray timing (SPS VUI timing, NAL
//! HRD, buffering-period and picture-timing SEI); for a stream-copied title that lacks it,
//! [`TimingRepair`] adds it the way tsMuxeR's `--insertSEI` did, with delays from the disc's
//! buffer model ([`scan_video`] checks the stream fits that model before the copy is chosen).
//! shortcut: T-STD buffer behaviour of the transport stream is not simulated.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use crate::bd_clip::{self, Clip, Codec, EpEntry, Playlist, Stream};
use crate::h264::{self, Hrd, Sps, Vbv};
use crate::tools::{ToolError, Toolchain};

/// PTS of the first picture (600 s, like tsMuxeR): leaves room for the PCR and earlier DTS.
const BASE_PTS: i64 = 54_000_000;
/// A PCR packet at least every 3000 ticks (33 ms; at every picture in practice): tsMuxeR's 7000
/// left up to 105 ms between two PCRs at 23.976 fps, the standard allows 100 ms.
const PCR_DELTA: i64 = 3000;
/// PAT / PMT with a PCR at least every 5000 ticks, so never more than 100 ms apart.
const PSI_DELTA: i64 = 5000;
const SIT_INTERVAL: i64 = 76_900;
const VBV_LEN: i64 = 45_000;
/// An audio track whose last unit is this far (10 s, 90 kHz) behind the video has ended. ffmpeg
/// interleaves its output within `max_interleave_delta` (default 10 s), so a running track never lags more.
const TRACK_ENDED_LAG: i64 = 900_000;
/// Files are padded to 32 packets (6144 bytes).
const ALIGN_PACKETS: usize = 32;
const ATS_MASK: u64 = 0x3FFF_FFFF;

/// Service information table with the AVC peak-rate descriptor, as tsMuxeR writes it.
const SIT: [u8; 28] = [
    0x7F, 0xF0, 0x19, 0xFF, 0xFF, 0xC1, 0x00, 0x00, 0xF0, 0x0A, 0x63, 0x08, 0xC1, 0xD4, 0xC0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x01, 0x80, 0x00, 0x03, 0x00,
    0x38, 0x6D,
];

/// CRC-32/MPEG-2 (PSI sections).
pub fn crc32_mpeg(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= (b as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 { crc << 1 ^ 0x04C1_1DB7 } else { crc << 1 };
        }
    }
    crc
}

// ---------------------------------------------------------------------------------------------
// Access units
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Video { idr: bool },
    /// AC-3 / DTS (core): extended stream 0xFD with the PES extension 0x71.
    CoreAudio,
    /// AC-3 core of a TrueHD track: extension 0x76, same PID as the TrueHD.
    TrueHdCore,
    /// DTS-HD extension substream (its own PES after the core's, same PTS) or a TrueHD access
    /// unit: extension 0x72.
    AudioExtension,
    /// LPCM and subtitle segments: private stream 1.
    Private,
}

/// One PES worth of data with its (90 kHz) time stamps.
#[derive(Debug, Clone)]
pub struct Au {
    pid: u16,
    kind: Kind,
    pts: i64,
    dts: i64,
    /// Duration in 90 kHz ticks (0 for subtitle segments).
    dur: i64,
    payload: Vec<u8>,
}

fn pes_bytes(au: &Au) -> Vec<u8> {
    let (sid, ext) = match au.kind {
        Kind::Video { .. } => (0xE0, None),
        Kind::CoreAudio => (0xFD, Some(0x71)),
        Kind::TrueHdCore => (0xFD, Some(0x76)),
        Kind::AudioExtension => (0xFD, Some(0x72)),
        Kind::Private => (0xBD, None),
    };
    let with_dts = au.dts != au.pts;
    let stamp = |marker: u8, t: i64| {
        let t = t as u64 & 0x1_FFFF_FFFF;
        [marker | (t >> 29) as u8 & 0x0E | 1, (t >> 22) as u8, (t >> 14) as u8 & 0xFE | 1, (t >> 7) as u8, (t << 1) as u8 | 1]
    };
    let mut hdr_data = Vec::new();
    hdr_data.extend(stamp(if with_dts { 0x31 } else { 0x21 }, au.pts));
    if with_dts {
        hdr_data.extend(stamp(0x11, au.dts));
    }
    if let Some(id) = ext {
        hdr_data.extend([0x01, 0x81, id]);
    }
    let total = 3 + hdr_data.len() + au.payload.len();
    let mut v = vec![0, 0, 1, sid];
    v.extend((if total <= 0xFFFF { total as u16 } else { 0 }).to_be_bytes());
    v.extend([0x84, (if with_dts { 0xC0 } else { 0x80 }) | u8::from(ext.is_some()), hdr_data.len() as u8]);
    v.extend(hdr_data);
    v.extend(&au.payload);
    v
}

// ---------------------------------------------------------------------------------------------
// Packetiser
// ---------------------------------------------------------------------------------------------

struct Packetizer<W: Write> {
    out: W,
    streams: Vec<Stream>,
    cc: HashMap<u16, u8>,
    /// Packets since the last PCR packet, still without arrival time.
    pending: Vec<[u8; bd_clip::PACKET]>,
    written: u32,
    first: Option<(i64, i64)>, // (min DTS, fixed PCR offset)
    last_pcr: Option<i64>,
    last_pmt: i64,
    last_sit: i64,
    prev27: i64,
    end_dts: i64,
    ep: Vec<EpEntry>,
}

impl<W: Write> Packetizer<W> {
    fn new(out: W, streams: Vec<Stream>) -> Self {
        Packetizer { out, streams, cc: HashMap::new(), pending: Vec::new(), written: 0, first: None, last_pcr: None, last_pmt: 0, last_sit: 0, prev27: 0, end_dts: 0, ep: Vec::new() }
    }

    fn count(&self) -> u32 {
        self.written + self.pending.len() as u32
    }

    fn push(&mut self, ts: [u8; 188]) {
        let mut p = [0u8; bd_clip::PACKET];
        p[4..].copy_from_slice(&ts);
        self.pending.push(p);
    }

    fn next_cc(&mut self, pid: u16) -> u8 {
        let c = self.cc.entry(pid).or_insert(0);
        let v = *c;
        *c = (v + 1) & 15;
        v
    }

    /// A PSI section in one packet.
    fn section(&mut self, pid: u16, body: &[u8]) {
        let mut ts = [0xFFu8; 188];
        ts[..4].copy_from_slice(&[0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10 | self.next_cc(pid)]);
        ts[4] = 0;
        ts[5..5 + body.len()].copy_from_slice(body);
        self.push(ts);
    }

    fn pat(&mut self) {
        let mut s = vec![0x00, 0xB0, 0x11, 0x00, 0x00, 0xC1, 0x00, 0x00, 0x00, 0x00, 0xE0, 0x1F, 0x00, 0x01, 0xE1, 0x00];
        s.extend(crc32_mpeg(&s).to_be_bytes());
        self.section(0, &s);
    }

    fn pmt(&mut self) {
        let mut es = Vec::new();
        for s in &self.streams {
            es.push(s.codec.coding_type());
            es.extend((0xE000 | s.pid).to_be_bytes());
            es.extend((0xF000 | s.es_info.len() as u16).to_be_bytes());
            es.extend(&s.es_info);
        }
        const PROGRAM_INFO: [u8; 12] = [0x05, 0x04, b'H', b'D', b'M', b'V', 0x88, 0x04, 0x0F, 0xFF, 0xFC, 0xFC];
        let len = 9 + PROGRAM_INFO.len() + es.len() + 4;
        let mut s = vec![0x02, 0xB0 | (len >> 8) as u8, len as u8, 0x00, 0x01, 0xC1, 0x00, 0x00];
        s.extend((0xE000 | bd_clip::PCR_PID).to_be_bytes());
        s.extend((0xF000 | PROGRAM_INFO.len() as u16).to_be_bytes());
        s.extend(PROGRAM_INFO);
        s.extend(es);
        s.extend(crc32_mpeg(&s).to_be_bytes());
        self.section(bd_clip::PMT_PID, &s);
    }

    fn pat_pmt(&mut self, pcr: i64, force: bool) {
        if force || pcr - self.last_pmt >= PSI_DELTA {
            self.last_pmt = pcr;
            self.pat();
            self.pmt();
            if force || pcr - self.last_sit > SIT_INTERVAL {
                self.last_sit = pcr;
                self.section(0x1F, &SIT);
            }
        }
    }

    /// PCR packet; gives every packet since the previous PCR its arrival time.
    fn pcr(&mut self, pcr: i64) -> io::Result<()> {
        let pid = bd_clip::PCR_PID;
        let mut ts = [0xFFu8; 188];
        let cc = self.cc.get(&pid).copied().unwrap_or(0); // carries no payload: counter stays
        ts[..4].copy_from_slice(&[0x47, (pid >> 8) as u8, pid as u8, 0x20 | cc]);
        ts[4] = 183;
        ts[5] = 0x10;
        let base = pcr as u64;
        ts[6..12].copy_from_slice(&[(base >> 25) as u8, (base >> 17) as u8, (base >> 9) as u8, (base >> 1) as u8, ((base & 1) << 7) as u8 | 0x7E, 0]);
        self.push(ts);
        let hi = pcr * 300;
        let inc = (hi - self.prev27) as f64 / self.pending.len() as f64;
        let mut cur = self.prev27 as f64;
        for mut p in std::mem::take(&mut self.pending) {
            cur += inc;
            p[..4].copy_from_slice(&((cur.round() as i64 as u64 & ATS_MASK) as u32).to_be_bytes());
            self.out.write_all(&p)?;
            self.written += 1;
        }
        self.prev27 = hi;
        self.last_pcr = Some(pcr);
        Ok(())
    }

    /// The PES as TS packets of `pid`; returns their count. `priority` sets `transport_priority`
    /// on every packet.
    fn pes(&mut self, pid: u16, data: &[u8], priority: bool) -> u32 {
        let mut n = 0;
        for (i, chunk) in data.chunks(184).enumerate() {
            let mut ts = [0xFFu8; 188];
            let cc = self.next_cc(pid);
            let (pusi, afc) = (if i == 0 { 0x40 } else { 0 }, if chunk.len() < 184 { 0x30 } else { 0x10 });
            let tp = if priority { 0x20 } else { 0 };
            ts[..4].copy_from_slice(&[0x47, pusi | tp | (pid >> 8) as u8, pid as u8, afc | cc]);
            let stuffing = 184 - chunk.len();
            if stuffing == 0 {
                ts[4..].copy_from_slice(chunk);
            } else {
                ts[4] = (stuffing - 1) as u8;
                if stuffing > 1 {
                    ts[5] = 0;
                }
                ts[4 + stuffing..].copy_from_slice(chunk);
            }
            self.push(ts);
            n += 1;
        }
        n
    }

    fn au(&mut self, au: &Au) -> io::Result<()> {
        if self.first.is_none() {
            let fixed = au.pts - VBV_LEN;
            self.prev27 = (fixed - 100) * 300;
            self.first = Some((au.dts, fixed));
        }
        let (min_dts, fixed) = self.first.expect("set above");
        let pcr = au.dts - min_dts + fixed;
        match self.last_pcr {
            None => {
                self.pat_pmt(pcr, true);
                self.pcr(pcr)?;
            }
            Some(last) if pcr - last >= PCR_DELTA => {
                self.pat_pmt(pcr, false);
                self.pcr(pcr)?;
            }
            _ => {}
        }
        let spn = self.count();
        // AC-3 and DTS core packets carry transport_priority (as from tsMuxeR): the PS4 feeds its
        // DTS decoder only those, so DTS without it stayed silent; DTS-HD extension, LPCM and
        // everything else go without. tsMuxeR marks TrueHD's AC-3 core too.
        let n = self.pes(au.pid, &pes_bytes(au), matches!(au.kind, Kind::CoreAudio | Kind::TrueHdCore));
        if let Kind::Video { idr: true } = au.kind {
            if self.ep.last().is_none_or(|e| au.pts as u64 > e.pts) {
                self.ep.push(EpEntry { pts: au.pts as u64, spn, len: (n + 1) * bd_clip::PACKET as u32 });
            }
        }
        self.end_dts = au.dts + au.dur;
        Ok(())
    }

    /// Pads to a whole number of 6144-byte units and writes everything out; returns the packet
    /// count and the EP map.
    fn finish(mut self) -> io::Result<(u32, Vec<EpEntry>)> {
        let Some((min_dts, fixed)) = self.first else { return Ok((0, Vec::new())) };
        let nulls = (ALIGN_PACKETS - self.count() as usize % ALIGN_PACKETS) % ALIGN_PACKETS;
        for _ in 0..nulls {
            let mut ts = [0xFFu8; 188];
            ts[..4].copy_from_slice(&[0x47, 0x1F, 0xFF, 0x10 | self.next_cc(0x1FFF)]);
            self.push(ts);
        }
        // The packets after the last PCR arrive up to the end of the last access unit.
        let hi = (self.end_dts - min_dts + fixed) * 300;
        let n = self.pending.len();
        if n > 0 {
            let inc = (hi - self.prev27) as f64 / n as f64;
            let mut cur = self.prev27 as f64;
            for mut p in std::mem::take(&mut self.pending) {
                cur += inc;
                p[..4].copy_from_slice(&((cur.round() as i64 as u64 & ATS_MASK) as u32).to_be_bytes());
                self.out.write_all(&p)?;
                self.written += 1;
            }
        }
        self.out.flush()?;
        Ok((self.written, self.ep))
    }
}

// ---------------------------------------------------------------------------------------------
// ffmpeg's transport stream
// ---------------------------------------------------------------------------------------------

struct Pes {
    pts: Option<i64>,
    dts: Option<i64>,
    payload: Vec<u8>,
}

fn parse_pes(d: &[u8]) -> Option<Pes> {
    if d.len() < 9 || d[..3] != [0, 0, 1] {
        return None;
    }
    let ts = |b: &[u8]| ((b[0] as i64 >> 1 & 7) << 30) | (b[1] as i64) << 22 | (b[2] as i64 >> 1) << 15 | (b[3] as i64) << 7 | b[4] as i64 >> 1;
    let hl = d[8] as usize;
    let body = d.get(9 + hl..)?;
    Some(Pes { pts: (d[7] & 0x80 != 0 && hl >= 5).then(|| ts(&d[9..])), dts: (d[7] & 0x40 != 0 && hl >= 10).then(|| ts(&d[14..])), payload: body.to_vec() })
}

/// Splits an MPEG-TS stream into the PES packets of its elementary streams (PIDs 0x100..0x1000,
/// numbered from 0x100 as ffmpeg assigns them).
struct TsReader<R: Read> {
    r: R,
    open: HashMap<u16, Vec<u8>>,
    ready: VecDeque<(usize, Pes)>,
    eof: bool,
}

impl<R: Read> TsReader<R> {
    fn new(r: R) -> Self {
        TsReader { r, open: HashMap::new(), ready: VecDeque::new(), eof: false }
    }

    fn complete(&mut self, pid: u16, data: Vec<u8>) -> io::Result<()> {
        let pes = parse_pes(&data).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "ffmpeg: invalid PES packet"))?;
        self.ready.push_back(((pid - 0x100) as usize, pes));
        Ok(())
    }

    fn next(&mut self) -> io::Result<Option<(usize, Pes)>> {
        while self.ready.is_empty() {
            if self.eof {
                return Ok(None);
            }
            let mut p = [0u8; 188];
            match self.r.read_exact(&mut p) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    self.eof = true;
                    let mut rest: Vec<_> = std::mem::take(&mut self.open).into_iter().collect();
                    rest.sort_by_key(|(pid, _)| *pid);
                    for (pid, data) in rest {
                        self.complete(pid, data)?;
                    }
                    continue;
                }
                Err(e) => return Err(e),
            }
            if p[0] != 0x47 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "ffmpeg: transport stream out of sync"));
            }
            let pid = (p[1] as u16 & 0x1F) << 8 | p[2] as u16;
            if !(0x100..0x1000).contains(&pid) || p[3] & 0x10 == 0 {
                continue;
            }
            let start = if p[3] & 0x20 != 0 { 5 + p[4] as usize } else { 4 };
            let Some(payload) = p.get(start..) else { continue };
            if p[1] & 0x40 != 0 {
                if let Some(done) = self.open.insert(pid, payload.to_vec()) {
                    self.complete(pid, done)?;
                }
            } else if let Some(buf) = self.open.get_mut(&pid) {
                buf.extend(payload);
            }
        }
        Ok(self.ready.pop_front())
    }
}

// ---------------------------------------------------------------------------------------------
// Elementary stream details
// ---------------------------------------------------------------------------------------------

struct VideoClock {
    n: i64,
    /// Decode position in half-frames (1 per field, 2 per frame).
    half_n: i64,
    pts0: Option<i64>,
    /// PTS-DTS delay in half-frames.
    delay: i64,
    /// One frame in 90 kHz ticks.
    dur: f64,
    fps: (u32, u32),
    /// Disc buffer (bit/s, bits) of a stream-copied title; `None` = pass the stream through.
    vbv: Option<(u64, u64)>,
    sps: Option<Sps>,
    repair: Option<TimingRepair>,
}

impl VideoClock {
    fn au(&mut self, pes: Pes, pid: u16) -> io::Result<Au> {
        let pts = pes.pts.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Video picture without PTS"))?;
        let first = self.n == 0;
        let pts0 = *self.pts0.get_or_insert(pts);
        let half_dur = self.dur / 2.0;
        if first {
            self.delay = ((pts - pes.dts.unwrap_or(pts)) as f64 / half_dur).round() as i64;
        }
        let mut payload = if first { strip_user_data_sei(&pes.payload) } else { pes.payload };
        if let Some(sps) = h264::nal_units(&payload)
            .into_iter()
            .find(|u| u.2 == h264::NAL_SPS)
            .and_then(|u| Sps::parse(h264::nal_body(&payload, u)))
        {
            self.sps = Some(sps);
        }
        let field = self.sps.as_ref().is_some_and(|s| s.is_field_pic(&payload));
        let step_half = if field { 1 } else { 2 };
        let idx_half = ((pts - pts0) as f64 / half_dur).round();
        let at_half = |half_frames: f64| BASE_PTS + (half_frames * half_dur).trunc() as i64;
        let half_n = self.half_n;
        let (pts, dts) = (at_half(idx_half), at_half((half_n - self.delay) as f64));
        self.n += 1;
        self.half_n += step_half;
        if first {
            if let Some(vbv) = self.vbv {
                let bad = |m: String| io::Error::new(io::ErrorKind::InvalidData, m);
                self.repair = timing_needed(&payload, vbv).map_err(bad)?.map(|sps| TimingRepair::new(&sps, self.fps, vbv));
            }
        }
        if let Some(repair) = &mut self.repair {
            payload = repair.apply(&payload, half_n, step_half, idx_half as i64 - (half_n - self.delay))?;
        }
        let dur = if field { (self.dur / 2.0) as i64 } else { self.dur as i64 };
        Ok(Au { pid, kind: Kind::Video { idr: is_idr(&payload) }, pts, dts, dur, payload })
    }
}

/// Whether a copied stream needs Blu-ray timing added, judged on its first access unit:
/// `Ok(None)` = it signals an HRD within the disc's buffer and carries both timing SEI,
/// `Ok(Some(sps))` = add it, `Err` = it cannot be added.
fn timing_needed(au: &[u8], (rate, size): (u64, u64)) -> Result<Option<Sps>, String> {
    let units = h264::nal_units(au);
    let sps = units
        .iter()
        .find(|u| u.2 == h264::NAL_SPS)
        .ok_or("the first picture has no sequence parameter set")?;
    let sps = Sps::parse(h264::nal_body(au, *sps)).ok_or("unreadable sequence parameter set")?;
    let sei: Vec<u32> = units.iter().filter(|u| u.2 == h264::NAL_SEI).flat_map(|&u| h264::sei_types(h264::nal_body(au, u))).collect();
    let signalled = sps.nal_hrd().is_some_and(|h| h.bit_rate <= rate && h.cpb_size <= size);
    if signalled && sei.contains(&h264::SEI_BUFFERING_PERIOD) && sei.contains(&h264::SEI_PIC_TIMING) {
        return Ok(None);
    }
    Ok(Some(sps))
}

/// Adds Blu-ray timing to a copied stream (progressive or interlaced): every SPS gets VUI timing
/// and the disc's NAL HRD, existing buffering-period / picture-timing SEI are replaced by ours
/// (buffering period at every IDR, picture timing on every picture), delays from the disc's
/// buffer model.
struct TimingRepair {
    fps: (u32, u32),
    hrd: Hrd,
    vbv: Vbv,
    /// Original SPS NAL -> (id, rewritten NAL).
    sps: HashMap<Vec<u8>, (u32, Vec<u8>)>,
    sps_id: u32,
    /// Half-frame position of the last buffering period.
    last_bp_half: i64,
    frame_secs: f64,
}

impl TimingRepair {
    fn new(sps: &Sps, fps: (u32, u32), (rate, size): (u64, u64)) -> Self {
        let hrd = Hrd::for_disc(rate, size);
        TimingRepair {
            fps,
            vbv: Vbv::new(hrd.bit_rate, hrd.cpb_size),
            hrd,
            sps: HashMap::new(),
            sps_id: sps.id,
            last_bp_half: 0,
            frame_secs: fps.1 as f64 / fps.0 as f64,
        }
    }

    /// Access unit at `half_n` (decode order, in half-frames: +1 per field, +2 per frame) with
    /// `step_half` (1 or 2) and `output_half_frames` between its removal and its display.
    fn apply(&mut self, au: &[u8], half_n: i64, step_half: i64, output_half_frames: i64) -> io::Result<Vec<u8>> {
        let bad = |m: String| io::Error::new(io::ErrorKind::InvalidData, m);
        let units = h264::nal_units(au);
        let idr = units.iter().any(|u| u.2 == h264::NAL_IDR);
        let removal = if half_n == 0 { 0 } else { half_n - self.last_bp_half };
        if idr {
            self.last_bp_half = half_n;
        }
        let mut out = Vec::with_capacity(au.len() + 64);
        let mut sei_at = None;
        for &u in &units {
            let body = h264::nal_body(au, u);
            match u.2 {
                h264::NAL_SPS => {
                    if !self.sps.contains_key(body) {
                        let sps = Sps::parse(body).ok_or_else(|| bad(format!("picture {}: unreadable sequence parameter set", half_n / 2)))?;
                        let rewritten = sps.with_timing(self.fps, &self.hrd);
                        self.sps.insert(body.to_vec(), (sps.id, rewritten));
                    }
                    let (id, nal) = &self.sps[body];
                    self.sps_id = *id;
                    out.extend([0, 0, 0, 1]);
                    out.extend(nal);
                }
                h264::NAL_SEI => {
                    sei_at.get_or_insert(out.len());
                    if let Some(kept) = h264::strip_timing_sei(body) {
                        out.extend([0, 0, 0, 1]);
                        out.extend(kept);
                    }
                }
                t => {
                    if (1..=5).contains(&t) {
                        sei_at.get_or_insert(out.len());
                    }
                    out.extend(&au[u.0..u.1]);
                }
            }
        }
        // Buffering period first among the SEI (D.2.1), after AUD / SPS / PPS.
        let fullness = self.vbv.fill();
        let buffering = idr.then(|| (self.sps_id, self.vbv.initial_delay(fullness)));
        let mut sei = vec![0, 0, 0, 1];
        sei.extend(h264::timing_sei(buffering, removal as u32, output_half_frames.max(0) as u32));
        let at = sei_at.unwrap_or(out.len());
        out.splice(at..at, sei);
        let pic_secs = if step_half == 1 { self.frame_secs / 2.0 } else { self.frame_secs };
        self.vbv
            .picture(out.len() as f64 * 8.0, pic_secs)
            .map_err(|missing| bad(format!("picture {} needs {missing:.0} bits more than the disc's video buffer holds", half_n / 2)))?;
        Ok(out)
    }
}

/// What the video of a stream-copy candidate looks like on the disc.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoScan {
    pub pictures: u64,
    /// Largest distance between two IDR pictures (and from the last one to the end), in frames.
    pub max_idr_gap: u64,
    /// Blu-ray timing will be added by the muxer.
    pub needs_timing: bool,
    /// First picture (and seconds into the title) whose bits are not in the disc's buffer yet.
    pub overflow: Option<(u64, f64)>,
    /// Interlaced stream (`!frame_mbs_only`); field-coded pictures advance the scan by half a frame.
    pub interlaced: bool,
}

impl VideoScan {
    /// Why the stream cannot be copied onto a title with keyframes at most `keyint` frames apart.
    pub fn issue(&self, keyint: u32) -> Option<String> {
        if let Some((_, secs)) = self.overflow {
            return Some(format!("bitrate peak at {secs:.1} s exceeds the disc's video buffer"));
        }
        (self.max_idr_gap > u64::from(keyint))
            .then(|| format!("keyframes up to {} frames apart (Blu-ray allows {keyint})", self.max_idr_gap))
    }
}

/// Reads a copy candidate's video (ffmpeg's MPEG-TS of [`scan_args`]) through the disc's buffer
/// model `vbv` (bit/s, bits) at `fps`. `Err` text: why the stream cannot be copied at all.
pub fn scan_video(ts: impl Read, fps: (u32, u32), vbv: (u64, u64)) -> io::Result<Result<VideoScan, String>> {
    let mut reader = TsReader::new(ts);
    let secs = fps.1 as f64 / fps.0 as f64;
    let mut model = Vbv::new(vbv.0, vbv.1);
    let mut scan = VideoScan { pictures: 0, max_idr_gap: 0, needs_timing: false, overflow: None, interlaced: false };
    let mut sps: Option<Sps> = None;
    let mut half_frames = 0u64;
    let mut last_idr_half = 0u64;
    let mut elapsed_secs = 0.0f64;
    while let Some((idx, pes)) = reader.next()? {
        if idx != 0 {
            continue;
        }
        let n = scan.pictures;
        if let Some(parsed) = h264::nal_units(&pes.payload)
            .into_iter()
            .find(|u| u.2 == h264::NAL_SPS)
            .and_then(|u| Sps::parse(h264::nal_body(&pes.payload, u)))
        {
            sps = Some(parsed);
        }
        if n == 0 {
            match timing_needed(&pes.payload, vbv) {
                Err(why) => return Ok(Err(why)),
                Ok(needs) => scan.needs_timing = needs.is_some(),
            }
            scan.interlaced = sps.as_ref().is_some_and(|s| !s.frame_mbs_only);
        }
        let field = sps.as_ref().is_some_and(|s| s.is_field_pic(&pes.payload));
        let pic_secs = if field { secs / 2.0 } else { secs };
        let step_half = if field { 1 } else { 2 };
        if h264::nal_units(&pes.payload).iter().any(|u| u.2 == h264::NAL_IDR) {
            scan.max_idr_gap = scan.max_idr_gap.max((half_frames - last_idr_half).div_ceil(2));
            last_idr_half = half_frames;
        }
        // shortcut: the SEI the muxer may add (~20 bytes a picture) is not counted here.
        if scan.overflow.is_none() && model.picture(pes.payload.len() as f64 * 8.0, pic_secs).is_err() {
            scan.overflow = Some((n, elapsed_secs));
        }
        half_frames += step_half;
        elapsed_secs += pic_secs;
        scan.pictures += 1;
    }
    scan.max_idr_gap = scan.max_idr_gap.max((half_frames - last_idr_half).div_ceil(2));
    Ok(Ok(scan))
}

/// ffmpeg arguments: the video of `input` (with `input_args`, e.g. `-i file`) copied into an
/// MPEG-TS pipe for [`scan_video`].
pub fn scan_args(input_args: Vec<OsString>, stream: u32) -> Vec<OsString> {
    let mut a: Vec<OsString> = vec!["-y".into()];
    a.extend(input_args);
    a.extend(["-map".into(), format!("0:{stream}").into()]);
    a.extend(["-c", "copy", "-an", "-sn", "-dn", "-pes_payload_size", "0", "-f", "mpegts", "pipe:1"].map(OsString::from));
    a
}

/// Positions of the NAL units (start of the header byte) of an Annex B access unit.
fn nal_starts(d: &[u8]) -> impl Iterator<Item = usize> + '_ {
    let mut i = 0;
    std::iter::from_fn(move || {
        while i + 3 < d.len() {
            if d[i + 2] > 1 {
                i += 3;
            } else if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
                i += 3;
                return Some(i);
            } else {
                i += 1;
            }
        }
        None
    })
}

/// An IDR picture with its SPS in the same access unit (a seek point).
fn is_idr(au: &[u8]) -> bool {
    let (mut sps, mut idr) = (false, false);
    for at in nal_starts(au) {
        match au[at] & 31 {
            7 => sps = true,
            5 => {
                idr = true;
                break;
            }
            1 => break,
            _ => {}
        }
    }
    sps && idr
}

/// Drops `user_data_unregistered` SEI (x264's version banner) from the first access unit; it
/// would precede the access unit delimiter.
fn strip_user_data_sei(au: &[u8]) -> Vec<u8> {
    let nals: Vec<usize> = nal_starts(au).collect();
    // Start of each NAL unit including its start code (4 bytes with the leading zero byte).
    let unit = |at: usize| at - 3 - usize::from(at >= 4 && au[at - 4] == 0);
    let mut out = Vec::with_capacity(au.len());
    for (i, &at) in nals.iter().enumerate() {
        let end = nals.get(i + 1).map_or(au.len(), |&n| unit(n));
        if !(au[at] & 31 == 6 && au.get(at + 1) == Some(&5)) {
            out.extend(&au[unit(at)..end]);
        }
    }
    out
}

/// Audio parameters read from the first frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AudioInfo {
    channels: u8,
    rate: u32,
    /// PMT descriptor bytes after the program-level ones.
    descriptor_tail: [u8; 4],
}

fn bits(d: &[u8], at: usize, n: usize) -> u32 {
    (at..at + n).fold(0, |v, b| v << 1 | (d.get(b / 8).copied().unwrap_or(0) >> (7 - b % 8) & 1) as u32)
}

fn ac3_info(f: &[u8]) -> Option<(AudioInfo, u32)> {
    if f.len() < 8 || f[..2] != [0x0B, 0x77] {
        return None;
    }
    let (fscod, frmsizecod, bsid, bsmod, acmod) = (f[4] >> 6, f[4] & 0x3F, f[5] >> 3, f[5] & 7, f[6] >> 5);
    let mut at = 51;
    if acmod & 1 != 0 && acmod != 1 {
        at += 2;
    }
    if acmod & 4 != 0 {
        at += 2;
    }
    let dsurmod = if acmod == 2 {
        let v = bits(f, at, 2);
        at += 2;
        v
    } else {
        0
    };
    let lfe = bits(f, at, 1);
    let channels = [2, 1, 2, 3, 3, 4, 4, 5][acmod as usize] + lfe as u8;
    let rate = [48000, 44100, 32000][fscod.min(2) as usize];
    let tail = [fscod << 5 | bsid, (frmsizecod >> 1) << 2 | dsurmod as u8, bsmod << 5 | acmod << 1, 0];
    Some((AudioInfo { channels, rate, descriptor_tail: tail }, 1536))
}

fn dts_hd_exss_info(ex: &[u8]) -> Option<(u8, u32)> {
    if ex.len() < 12 || ex[..4] != [0x64, 0x58, 0x20, 0x25] {
        return None;
    }
    let mut pos = 40; // syncword (32) + reserved (8)
    pos += 2; // nuExtSSIndex
    let wide = bits(ex, pos, 1) != 0;
    pos += 1;
    pos += if wide { 12 } else { 8 }; // nuExtSSHeaderSize
    pos += if wide { 20 } else { 16 }; // nuExtSSFsize
    let static_fields = bits(ex, pos, 1) != 0;
    pos += 1;
    if !static_fields {
        return None;
    }
    pos += 5; // nuRefClockCode (2) + nuExSSFrameDurationCode (3)
    pos += if bits(ex, pos, 1) != 0 { 37 } else { 1 }; // bTimeStampFlag (+ 36-bit timestamp)
    let n_pres = bits(ex, pos, 3) as usize + 1;
    pos += 3;
    let n_assets = bits(ex, pos, 3) as usize + 1;
    pos += 3;
    let mut masks = Vec::with_capacity(n_pres);
    for _ in 0..n_pres {
        masks.push(bits(ex, pos, n_assets));
        pos += n_assets;
    }
    for &mask in &masks {
        for a in 0..n_assets {
            if (mask >> (n_assets - 1 - a)) & 1 != 0 {
                pos += 8; // nuActiveAssetMask
            }
        }
    }
    if bits(ex, pos, 1) != 0 {
        return None; // bMixMetadataEnbl: variable-length mix table; fall back to core
    }
    pos += 1;
    // First AudioAssetDescriptor (ETSI TS 102 114 section 7.4.2):
    pos += 12; // nuAssetDescriptFsize (9) + nuAssetIndex (3)
    pos += if bits(ex, pos, 1) != 0 { 5 } else { 1 }; // bAssetTypeDescrPresent (+ 4)
    pos += if bits(ex, pos, 1) != 0 { 25 } else { 1 }; // bLanguageDescrPresent (+ 24)
    if bits(ex, pos, 1) != 0 {
        let len = bits(ex, pos + 1, 10) as usize + 1;
        pos += 11 + len * 8;
    } else {
        pos += 1;
    }
    pos += 5; // nuBitResolution
    let rate_idx = bits(ex, pos, 4) as usize;
    pos += 4;
    let channels = bits(ex, pos, 8) as u8 + 1;
    if pos + 8 > ex.len() * 8 {
        return None;
    }
    const RATES: [u32; 16] = [8000, 16000, 32000, 64000, 128000, 22050, 44100, 88200, 176400, 352800, 12000, 24000, 48000, 96000, 192000, 384000];
    Some((channels, RATES[rate_idx & 15]))
}

/// Samples and sample rate of a DTS core frame.
fn dts_core(f: &[u8]) -> Option<(u32, u32)> {
    if f.len() < 16 || f[..4] != [0x7F, 0xFE, 0x80, 0x01] {
        return None;
    }
    Some(((bits(f, 39, 7) + 1) * 32, dts_core_rate(bits(f, 66, 4))))
}

fn dts_core_rate(sfreq: u32) -> u32 {
    match sfreq {
        1 => 8000,
        2 => 16000,
        3 => 32000,
        6 => 11025,
        7 => 22050,
        8 => 44100,
        11 => 12000,
        12 => 24000,
        _ => 48000,
    }
}

fn dts_info(f: &[u8]) -> Option<(AudioInfo, u32)> {
    let (core_samples, core_rate) = dts_core(f)?;
    let core_size = bits(f, 46, 14) as usize + 1;
    let amode = bits(f, 60, 6);
    let lfe = bits(f, 66 + 4 + 5 + 5 + 3 + 1 + 1, 2) != 0;
    const CH: [u8; 16] = [1, 2, 2, 2, 2, 3, 3, 4, 4, 5, 6, 6, 6, 7, 8, 8];
    let core_channels = CH[amode as usize & 15] + u8::from(lfe);
    let (channels, rate) = match f.get(core_size..).and_then(dts_hd_exss_info) {
        Some((hd_ch, hd_rate)) => (hd_ch.max(core_channels), hd_rate.max(core_rate)),
        None => (core_channels, core_rate),
    };
    let samples = if rate > core_rate && rate.is_multiple_of(core_rate) {
        core_samples * (rate / core_rate)
    } else {
        core_samples
    };
    Some((AudioInfo { channels, rate, descriptor_tail: [0; 4] }, samples))
}

/// Length of the DTS core of a frame that continues with a DTS-HD extension substream (sync
/// 0x64582025); `None` for a core-only frame.
fn dts_core_len(f: &[u8]) -> Option<usize> {
    let core = bits(f, 46, 14) as usize + 1;
    (f.len() > core + 4 && f[core..core + 4] == [0x64, 0x58, 0x20, 0x25]).then_some(core)
}

/// BD LPCM access unit: 4-byte header (size, channel assignment + rate, bits).
fn lpcm_info(f: &[u8]) -> Option<(AudioInfo, u32)> {
    if f.len() < 5 {
        return None;
    }
    let size = u16::from_be_bytes([f[0], f[1]]) as u32;
    let rate = match f[2] & 15 {
        4 => 96000,
        5 => 192000,
        _ => 48000,
    };
    const CH: [u8; 13] = [0, 1, 0, 2, 3, 3, 4, 4, 5, 5, 6, 7, 8];
    let channels = *CH.get((f[2] >> 4) as usize)?;
    let bytes = match f[3] >> 6 {
        1 => 2,
        _ => 3,
    };
    let samples = size / (bytes * (channels as u32 + channels as u32 % 2));
    Some((AudioInfo { channels, rate, descriptor_tail: [f[2], 0, 0, 0] }, samples))
}

struct AudioClock {
    codec: Codec,
    samples: u64,
    info: Option<AudioInfo>,
    /// LPCM: PCM bytes not yet cut into 5 ms frames, and the header bytes of the stream; TrueHD:
    /// bytes of an access unit split across ffmpeg packets.
    pcm: Vec<u8>,
    header: [u8; 2],
    frames: u64,
}

impl AudioClock {
    fn new(codec: Codec) -> Self {
        AudioClock { codec, samples: 0, info: None, pcm: Vec::new(), header: [0; 2], frames: 0 }
    }

    fn au(&mut self, pes: Pes, pid: u16) -> io::Result<Vec<Au>> {
        let bad = || io::Error::new(io::ErrorKind::InvalidData, format!("Audiospur 0x{pid:x}: unexpected frame format"));
        if self.codec == Codec::Lpcm {
            let (info, _) = lpcm_info(&pes.payload).ok_or_else(bad)?;
            self.info.get_or_insert(info);
            self.header = [pes.payload[2], pes.payload[3]];
            self.pcm.extend(&pes.payload[4..]);
            return Ok(self.lpcm_frames(pid));
        }
        if self.codec == Codec::TrueHd {
            self.pcm.extend(pes.payload);
            return self.truehd_aus(pid);
        }
        let (info, frame) = if self.codec == Codec::Ac3 { ac3_info(&pes.payload) } else { dts_info(&pes.payload) }.ok_or_else(bad)?;
        let rate = self.info.get_or_insert(info).rate as u64;
        // DTS(-HD) frames are timed by their core (the substream header lacks its rate fields in most
        // frames): the core's duration counted at the track's rate.
        let frame = match self.codec {
            Codec::Ac3 => frame as u64,
            _ => dts_core(&pes.payload).map_or(frame as u64, |(samples, core_rate)| samples as u64 * rate / core_rate as u64),
        };
        let pts = BASE_PTS + (self.samples * 90_000 / rate) as i64;
        self.samples += frame;
        let dur = (self.samples * 90_000 / rate) as i64 - (pts - BASE_PTS);
        let mut payload = pes.payload;
        // DTS-HD: the core and the extension substream go into separate PES (as on pressed discs
        // and from tsMuxeR); a single PES with both made the PS4 reject every DTS track of the title.
        let ext = (self.codec != Codec::Ac3).then(|| dts_core_len(&payload)).flatten().map(|core| payload.split_off(core));
        let mut aus = vec![Au { pid, kind: Kind::CoreAudio, pts, dts: pts, dur, payload }];
        aus.extend(ext.map(|payload| Au { pid, kind: Kind::AudioExtension, pts, dts: pts, dur, payload }));
        Ok(aus)
    }

    /// One PES per TrueHD access unit (as tsMuxeR and pressed discs have it), each 1/1200 s;
    /// the channel count and descriptor come from the AC-3 core (see [`MuxJob::mux`]).
    fn truehd_aus(&mut self, pid: u16) -> io::Result<Vec<Au>> {
        let mut out = Vec::new();
        while self.pcm.len() >= 2 {
            let len = ((self.pcm[0] as usize & 0x0F) << 8 | self.pcm[1] as usize) * 2;
            if len < 4 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("Audio track 0x{pid:x}: invalid TrueHD access unit")));
            }
            if self.pcm.len() < len {
                break;
            }
            let payload: Vec<u8> = self.pcm.drain(..len).collect();
            // Major sync: the sampling rate in the high nibble after it.
            if self.info.is_none() && payload.get(4..8) == Some(&[0xF8, 0x72, 0x6F, 0xBA]) {
                let rate = match payload.get(8).map(|b| b >> 4) {
                    Some(1) => 96_000,
                    Some(2) => 192_000,
                    _ => 48_000,
                };
                self.info = Some(AudioInfo { channels: 0, rate, descriptor_tail: [0; 4] });
            }
            let pts = BASE_PTS + self.frames as i64 * 75;
            self.frames += 1;
            out.push(Au { pid, kind: Kind::AudioExtension, pts, dts: pts, dur: 75, payload });
        }
        Ok(out)
    }

    /// ffmpeg's LPCM frames are 7.5 ms; BD LPCM access units are 5 ms (240 samples at 48 kHz),
    /// cut from the contiguous sample bytes; a trailing partial frame is dropped.
    fn lpcm_frames(&mut self, pid: u16) -> Vec<Au> {
        let Some(info) = self.info else { return Vec::new() };
        let bytes = if self.header[1] >> 6 == 1 { 2 } else { 3 };
        let samples = info.rate / 200;
        let frame_len = (samples * bytes * (info.channels as u32 + info.channels as u32 % 2)) as usize;
        let mut out = Vec::new();
        while self.pcm.len() >= frame_len {
            let mut payload = Vec::with_capacity(4 + frame_len);
            payload.extend((frame_len as u16).to_be_bytes());
            // The first access unit carries the start flag (0x20 in the last header byte).
            payload.extend([self.header[0], self.header[1] & 0xC0 | if self.frames == 0 { 0x20 } else { 0 }]);
            payload.extend(self.pcm.drain(..frame_len));
            let pts = BASE_PTS + (self.frames * samples as u64 * 90_000 / info.rate as u64) as i64;
            let dur = ((self.frames + 1) * samples as u64 * 90_000 / info.rate as u64) as i64 - (pts - BASE_PTS);
            out.push(Au { pid, kind: Kind::Private, pts, dts: pts, dur, payload });
            self.frames += 1;
        }
        out
    }
}

fn audio_stream(pid: u16, codec: Codec, lang: [u8; 3], info: AudioInfo) -> Stream {
    let presentation = match info.channels {
        2 => 3,
        c if c > 3 => 6,
        c => c,
    };
    let rate_index = match info.rate {
        96000 => 4,
        192000 => 5,
        _ => 1,
    };
    let mut es_info = Vec::new();
    match codec {
        Codec::Ac3 | Codec::TrueHd => {
            es_info.extend([0x05, 0x04, b'A', b'C', b'-', b'3', 0x81, 0x04]);
            es_info.extend(info.descriptor_tail);
        }
        Codec::Lpcm => es_info.extend([0x05, 0x08, b'H', b'D', b'M', b'V', 0xFF, 0x80, presentation << 4 | rate_index, 0xFF]),
        _ => {}
    }
    Stream { pid, codec, lang, attr: presentation << 4 | rate_index, es_info }
}

// ---------------------------------------------------------------------------------------------
// Subtitle files
// ---------------------------------------------------------------------------------------------

/// Segments of a `.sup` stream as PES payloads (segment type, length, data) with their stamps.
fn sup_aus(sup: &[u8], pid: u16) -> io::Result<Vec<Au>> {
    let mut aus = Vec::new();
    let mut i = 0;
    while i < sup.len() {
        let bad = || io::Error::new(io::ErrorKind::InvalidData, format!("invalid .sup format at byte {i}"));
        let h = sup.get(i..i + 13).filter(|h| &h[..2] == b"PG").ok_or_else(bad)?;
        let n = |at: usize| u32::from_be_bytes([h[at], h[at + 1], h[at + 2], h[at + 3]]) as i64;
        let len = u16::from_be_bytes([h[11], h[12]]) as usize;
        let data = sup.get(i + 10..i + 13 + len).ok_or_else(bad)?;
        let (pts, dts) = (BASE_PTS + n(2), if n(6) == 0 { BASE_PTS + n(2) } else { BASE_PTS + n(6) });
        aus.push(Au { pid, kind: Kind::Private, pts, dts, dur: 0, payload: data.to_vec() });
        i += 13 + len;
    }
    Ok(aus)
}

/// Checks that `sup` splits into whole `.sup` segments, exactly as [`MuxJob::mux`] reads it.
pub fn validate_sup(sup: &[u8]) -> io::Result<()> {
    sup_aus(sup, 0).map(drop)
}

// ---------------------------------------------------------------------------------------------
// The job
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct VideoSpec {
    pub fps: (u32, u32),
    pub width: u32,
    /// 1080i-flagged material (x264 `fake-interlaced`).
    pub interlaced: bool,
    /// Stream-copied title: the disc's video buffer (bit/s, bits) for [`TimingRepair`].
    pub copy_vbv: Option<(u64, u64)>,
}

#[derive(Debug, Clone)]
pub struct SubSpec {
    pub sup: PathBuf,
    pub lang: [u8; 3],
    /// Interactive Graphics (menu) instead of Presentation Graphics.
    pub ig: bool,
}

/// One clip + playlist to write.
#[derive(Debug, Clone)]
pub struct MuxJob {
    /// Encoded title: video first, then the audio tracks in `audio` order, then the AC-3 core of
    /// each TrueHD track in track order.
    pub mkv: PathBuf,
    pub video: VideoSpec,
    pub audio: Vec<(Codec, [u8; 3])>,
    pub subs: Vec<SubSpec>,
    /// Chapter marks (seconds from the start); empty = one mark at the start.
    pub chapters: Vec<f64>,
    /// Clip / playlist number.
    pub number: usize,
    /// The playlist waits forever at its end (menu pages).
    pub still: bool,
    /// `BDMV` folder.
    pub bdmv: PathBuf,
    pub duration_secs: f64,
}

/// Creates the folders tsMuxeR created below `BDMV` (and the empty `CERTIFICATE`).
pub fn create_skeleton(bdmv: &Path) -> io::Result<()> {
    for d in ["AUXDATA", "BACKUP/BDJO", "BACKUP/CLIPINF", "BACKUP/JAR", "BACKUP/PLAYLIST", "BDJO", "CLIPINF", "JAR", "META", "PLAYLIST", "STREAM"] {
        std::fs::create_dir_all(bdmv.join(d))?;
    }
    Ok(())
}

impl MuxJob {
    /// ffmpeg arguments: stream copy of the title into an MPEG-TS pipe.
    pub fn ffmpeg_args(&self) -> Vec<OsString> {
        let mut a: Vec<OsString> = vec!["-y".into(), "-i".into(), self.mkv.clone().into(), "-map".into(), "0:v:0".into()];
        for k in 0..self.audio.len() + self.truehd_tracks().count() {
            a.extend(["-map".into(), format!("0:a:{k}").into()]);
        }
        a.extend(["-c", "copy"].map(OsString::from));
        for (k, (codec, _)) in self.audio.iter().enumerate() {
            if *codec == Codec::Lpcm {
                a.extend([format!("-c:a:{k}").into(), "pcm_bluray".into()]);
            }
        }
        a.extend(["-pes_payload_size", "0", "-f", "mpegts", "pipe:1"].map(OsString::from));
        a
    }

    /// Indices into `audio` of the TrueHD tracks (each with an AC-3 core stream after all tracks).
    fn truehd_tracks(&self) -> impl Iterator<Item = usize> + '_ {
        self.audio.iter().enumerate().filter(|(_, (c, _))| *c == Codec::TrueHd).map(|(k, _)| k)
    }

    /// Muxes the transport stream `ts` (ffmpeg's output for [`Self::ffmpeg_args`]) and writes the
    /// clip's `.m2ts`, `.clpi` and `.mpls` (and their `BACKUP` copies).
    pub fn mux(&self, ts: impl Read) -> io::Result<MuxSummary> {
        let n = self.number;
        let m2ts = self.bdmv.join(format!("STREAM/{n:05}.m2ts"));
        let bad = |m: String| io::Error::new(io::ErrorKind::InvalidData, m);
        let dur = 90_000.0 * self.video.fps.1 as f64 / self.video.fps.0 as f64;

        // Subtitle segments are known up front.
        let mut streams: Vec<Stream> = Vec::new();
        let mut sub_aus: Vec<Au> = Vec::new();
        let (mut pg, mut ig) = (0u16, 0u16);
        for s in &self.subs {
            let (pid, codec) = if s.ig { (bd_clip::IG_PID + ig, Codec::Ig) } else { (bd_clip::PGS_PID + pg, Codec::Pgs) };
            if s.ig { ig += 1 } else { pg += 1 }
            let named = |e: io::Error| io::Error::new(e.kind(), format!("Subtitle file {}: {e}", s.sup.display()));
            sub_aus.extend(sup_aus(&std::fs::read(&s.sup).map_err(named)?, pid).map_err(named)?);
            streams.push(Stream { pid, codec, lang: s.lang, attr: 0, es_info: Vec::new() });
        }

        // Video and audio come from ffmpeg; their stream details are known after the first frames.
        let mut reader = TsReader::new(ts);
        let mut video = VideoClock { n: 0, half_n: 0, pts0: None, delay: 0, dur, fps: self.video.fps, vbv: self.video.copy_vbv, sps: None, repair: None };
        let mut audio: Vec<AudioClock> = self.audio.iter().map(|&(codec, _)| AudioClock::new(codec)).collect();
        // TrueHD cores: ffmpeg streams after the tracks, written into their TrueHD track's PID.
        let mut cores: Vec<(usize, AudioClock)> = self.truehd_tracks().map(|k| (k, AudioClock::new(Codec::Ac3))).collect();
        let mut queues: Vec<VecDeque<Au>> = (0..1 + audio.len() + cores.len()).map(|_| VecDeque::new()).collect();
        let mut sub_queue: VecDeque<Au> = {
            sub_aus.sort_by_key(|a| (a.dts, a.pid));
            sub_aus.into()
        };
        // DTS of the last unit queued per stream (video first); see `TRACK_ENDED_LAG`.
        let mut last_dts: Vec<Option<i64>> = vec![None; queues.len()];
        let mut ended = false;
        let mut packetizer: Option<Packetizer<BufWriter<std::fs::File>>> = None;
        let mut max_idx_pts = 0i64;
        let mut ep: Vec<EpEntry> = Vec::new();
        let mut packets = 0u32;

        loop {
            if !ended {
                match reader.next()? {
                    Some((idx, pes)) if idx < queues.len() => {
                        if idx == 0 {
                            let au = video.au(pes, bd_clip::VIDEO_PID)?;
                            max_idx_pts = max_idx_pts.max(au.pts);
                            last_dts[0] = Some(au.dts);
                            queues[0].push_back(au);
                        } else {
                            let aus = if idx <= audio.len() {
                                audio[idx - 1].au(pes, bd_clip::AUDIO_PID + idx as u16 - 1)?
                            } else {
                                let (k, core) = &mut cores[idx - 1 - audio.len()];
                                let aus = core.au(pes, bd_clip::AUDIO_PID + *k as u16)?;
                                aus.into_iter().map(|a| Au { kind: Kind::TrueHdCore, ..a }).collect()
                            };
                            queues[idx].extend(aus);
                            if let Some(a) = queues[idx].back() {
                                last_dts[idx] = Some(a.dts);
                            }
                        }
                    }
                    Some((idx, _)) => return Err(bad(format!("ffmpeg delivered an unexpected data stream {idx}"))),
                    None => ended = true,
                }
            }
            // Every running stream needs a queued unit before the earliest one can be written; an
            // audio track far behind the video has ended and must not hold the video in memory.
            // (For the video itself the lag is 0, so it always waits.)
            let waits = |q: &VecDeque<Au>, last: &Option<i64>| q.is_empty() && !last.zip(last_dts[0]).is_some_and(|(a, v)| v - a > TRACK_ENDED_LAG);
            while (ended || !queues.iter().zip(&last_dts).any(|(q, l)| waits(q, l))) && (!queues.iter().all(VecDeque::is_empty) || !sub_queue.is_empty()) {
                if packetizer.is_none() {
                    if queues[0].is_empty() {
                        return Err(bad("ffmpeg delivered no video".into()));
                    }
                    // Stream list (and with it the PMT) is complete once all first frames are in.
                    let mut all = vec![video_stream(&self.video)];
                    for (k, a) in audio.iter().enumerate() {
                        let empty = || bad(format!("Audio track {} is empty", k + 1));
                        let mut info = a.info.ok_or_else(empty)?;
                        if let Some((_, core)) = cores.iter().find(|(c, _)| *c == k) {
                            info = AudioInfo { rate: info.rate, ..core.info.ok_or_else(empty)? };
                        }
                        all.push(audio_stream(bd_clip::AUDIO_PID + k as u16, a.codec, self.audio[k].1, info));
                    }
                    all.extend(streams.iter().cloned());
                    all.sort_by_key(|s| s.pid);
                    streams = all;
                    if let Some(dir) = m2ts.parent() {
                        std::fs::create_dir_all(dir)?;
                    }
                    packetizer = Some(Packetizer::new(BufWriter::with_capacity(1 << 22, std::fs::File::create(&m2ts)?), streams.clone()));
                }
                // Earliest decode time; ties by PID, then a TrueHD core before its access units.
                let key = |a: &Au| (a.dts, a.pid, a.kind == Kind::AudioExtension);
                let heads = queues.iter().enumerate().filter_map(|(i, q)| q.front().map(|a| (key(a), Some(i)))).chain(sub_queue.front().map(|a| (key(a), None)));
                let Some((_, from)) = heads.min_by_key(|&(k, _)| k) else { break };
                let au = match from {
                    Some(i) => queues[i].pop_front(),
                    None => sub_queue.pop_front(),
                }
                .expect("head exists");
                packetizer.as_mut().expect("created above").au(&au)?;
            }
            if ended && queues.iter().all(VecDeque::is_empty) && sub_queue.is_empty() {
                break;
            }
        }
        if let Some(p) = packetizer.take() {
            (packets, ep) = p.finish()?;
        }
        if packets == 0 {
            return Err(bad("ffmpeg delivered no data".into()));
        }
        if ep.is_empty() {
            return Err(bad(format!("{n:05}.m2ts: no IDR picture with SPS found, the clip cannot be played")));
        }

        // Clip and playlist: the clip ends one frame after the last picture's PTS.
        let frames = ((max_idx_pts - BASE_PTS) as f64 / dur).round() + 1.0;
        let (start, end) = ((BASE_PTS / 2) as u32, ((BASE_PTS as f64 + frames * dur) as i64 / 2) as u32);
        let clip = Clip { streams, packets, start, end, ep };
        let list = Playlist { clip: n, start, end, marks: &self.chapters, still: self.still, streams: &clip.streams };
        let (clpi, mpls) = (bd_clip::clpi(&clip), bd_clip::mpls(&list));
        for dir in [self.bdmv.clone(), self.bdmv.join("BACKUP")] {
            std::fs::create_dir_all(dir.join("CLIPINF"))?;
            std::fs::create_dir_all(dir.join("PLAYLIST"))?;
            std::fs::write(dir.join(format!("CLIPINF/{n:05}.clpi")), &clpi)?;
            std::fs::write(dir.join(format!("PLAYLIST/{n:05}.mpls")), &mpls)?;
        }
        Ok(MuxSummary { packets, pictures: video.n as u64, idr: clip.ep.len() })
    }
}

fn video_stream(v: &VideoSpec) -> Stream {
    let attr = bd_clip::video_format(v.width, v.interlaced) << 4 | bd_clip::frame_rate_index(v.fps);
    let mut es_info = vec![0x05, 0x08, b'H', b'D', b'M', b'V', 0xFF, 0x1B, attr, 0x3F];
    es_info.shrink_to_fit();
    Stream { pid: bd_clip::VIDEO_PID, codec: Codec::H264, lang: *b"und", attr, es_info }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MuxSummary {
    pub packets: u32,
    pub pictures: u64,
    pub idr: usize,
}

/// Runs ffmpeg and muxes its output ([`MuxJob::mux`]); returns a log line.
pub async fn mux_title(tools: &Toolchain, job: &MuxJob) -> Result<String, ToolError> {
    let owned = job.clone();
    let summary = tools
        .ffmpeg_sink(&job.ffmpeg_args(), job.duration_secs, |_| {}, move |pipe| owned.mux(std::io::BufReader::with_capacity(1 << 20, pipe)))
        .await?;
    Ok(format!("{:05}.m2ts: {} packets, {} pictures, {} entry points\n", job.number, summary.packets, summary.pictures, summary.idr))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn crc_check_value() {
        assert_eq!(crc32_mpeg(b"123456789"), 0x0376_E6E7);
        // The PAT of every tsMuxeR clip.
        let pat = unhex("00b0110000c100000000e01f0001e100");
        assert_eq!(crc32_mpeg(&pat).to_be_bytes(), [0x23, 0x5A, 0xAB, 0x82]);
    }

    #[test]
    fn pes_header_layouts() {
        let au = |kind, pts, dts| Au { pid: 0x1011, kind, pts, dts, dur: 0, payload: vec![1, 2, 3] };
        // Picture with PTS and DTS: flags 0x84 0xC0, 10 bytes of stamps, length without the first 6 bytes.
        let v = pes_bytes(&au(Kind::Video { idr: false }, 54_000_000, 53_992_493));
        assert_eq!(&v[..9], &[0, 0, 1, 0xE0, 0, 16, 0x84, 0xC0, 10]);
        assert_eq!(&v[9..14], &[0x31, 0x0C, 0xDF, 0xF3, 0x01]);
        assert_eq!(&v[14..19], &[0x11, 0x0C, 0xDF, 0xB8, 0x5B]);
        assert_eq!(&v[19..], &[1, 2, 3]);
        // Audio: private stream with the extension 0x71; PTS only.
        let a = pes_bytes(&au(Kind::CoreAudio, 54_000_000, 54_000_000));
        assert_eq!(&a[..9], &[0, 0, 1, 0xFD, 0, 14, 0x84, 0x81, 8]);
        assert_eq!(&a[14..17], &[0x01, 0x81, 0x71]);
        // Over 64 KiB the length stays 0.
        let big = Au { payload: vec![0; 70_000], ..au(Kind::Video { idr: false }, 0, 0) };
        assert_eq!(&pes_bytes(&big)[4..6], &[0, 0]);
    }

    #[test]
    fn audio_frame_headers() {
        // AC-3 stereo 192 kbit/s (first frame of tsMuxeR's test clip).
        let (info, samples) = ac3_info(&unhex("0b77fe95144043e106f46370")).unwrap();
        assert_eq!((info.channels, info.rate, samples, info.descriptor_tail), (2, 48000, 1536, [0x08, 0x28, 0x04, 0]));
        // Mono: acmod 1, no mix levels in front of lfeon.
        let (mono, _) = ac3_info(&unhex("0b77fe9514402f84")).unwrap();
        assert_eq!((mono.channels, mono.descriptor_tail[2]), (1, 0x02));
        // DTS core stereo, 512 samples per frame.
        let (dts, samples) = dts_info(&unhex("7ffe8001fc3c3ff0b5e001380003ef7fe006db15")).unwrap();
        assert_eq!((dts.channels, dts.rate, samples), (2, 48000, 512));
        // BD LPCM, 24 bit stereo: 4-byte header, 5 ms = 240 samples * 6 bytes.
        let mut f = vec![0x05, 0xA0, 0x31, 0xC0];
        f.resize(4 + 1440, 0);
        let (pcm, samples) = lpcm_info(&f).unwrap();
        assert_eq!((pcm.channels, pcm.rate, samples), (2, 48000, 240));
        assert!(ac3_info(&[0; 16]).is_none() && dts_info(&[0; 16]).is_none() && lpcm_info(&[0; 2]).is_none());
    }

    #[test]
    fn lpcm_is_cut_into_5_ms_frames() {
        let mut clock = AudioClock::new(Codec::Lpcm);
        // ffmpeg's 7.5 ms frames: 360 stereo samples of 24 bit.
        let frame = |fill: u8| {
            let mut p = vec![0x08, 0x70, 0x31, 0xC0];
            p.extend(vec![fill; 2160]);
            Pes { pts: Some(0), dts: None, payload: p }
        };
        let mut aus = clock.au(frame(1), 0x1100).unwrap();
        aus.extend(clock.au(frame(2), 0x1100).unwrap());
        // 720 samples = 3 frames of 240; the first one has the start flag.
        assert_eq!(aus.len(), 3);
        assert_eq!(&aus[0].payload[..4], &[0x05, 0xA0, 0x31, 0xE0]);
        assert_eq!(&aus[1].payload[..4], &[0x05, 0xA0, 0x31, 0xC0]);
        assert_eq!(aus.iter().map(|a| a.pts - BASE_PTS).collect::<Vec<_>>(), vec![0, 450, 900]);
        // The second frame's bytes continue the sample stream: frame 2 holds 120 old + 120 new samples.
        assert_eq!((aus[1].payload[4], aus[1].payload[4 + 720], aus[2].payload[4]), (1, 2, 2));
    }

    #[test]
    fn nal_helpers() {
        let sps = [0, 0, 0, 1, 0x67, 1, 2];
        let au = |nals: &[&[u8]]| nals.iter().flat_map(|n| n.iter().copied()).collect::<Vec<u8>>();
        let aud = [0, 0, 0, 1, 0x09, 0x10];
        let idr = [0, 0, 1, 0x65, 9];
        let p = [0, 0, 1, 0x41, 9];
        assert!(is_idr(&au(&[&aud, &sps, &idr])));
        // No SPS in front: not a usable seek point; a P slice ends the search.
        assert!(!is_idr(&au(&[&aud, &idr])) && !is_idr(&au(&[&aud, &p, &sps, &idr])));
        // x264's banner (SEI payload type 5) before the AUD is dropped, other SEI stay.
        let banner = [0, 0, 1, 0x06, 5, 2, 7, 7, 0x80];
        let timing = [0, 0, 1, 0x06, 1, 1, 0, 0x80];
        let stripped = strip_user_data_sei(&au(&[&banner, &aud, &timing, &idr]));
        assert_eq!(stripped, au(&[&aud, &timing, &idr]));
    }

    #[test]
    fn packetizer_pads_and_stamps() {
        let streams = vec![Stream { pid: bd_clip::VIDEO_PID, codec: Codec::H264, lang: *b"und", attr: 0x61, es_info: vec![] }];
        let mut out = Vec::new();
        let (packets, ep) = {
            let mut p = Packetizer::new(&mut out, streams);
            for i in 0..4i64 {
                let payload = [&[0, 0, 0, 1, 0x67][..], &[0, 0, 1, 0x65], &vec![0xAA; 1000 * (i as usize + 1)]].concat();
                let au = Au { pid: bd_clip::VIDEO_PID, kind: Kind::Video { idr: true }, pts: BASE_PTS + i * 3754, dts: BASE_PTS + i * 3754 - 7508, dur: 3754, payload };
                p.au(&au).unwrap();
            }
            p.finish().unwrap()
        };
        assert_eq!(out.len(), packets as usize * 192);
        assert_eq!(packets % 32, 0, "whole 6144-byte units");
        assert_eq!(ep.len(), 4);
        // PAT, PMT, SIT, PCR, then the first picture; its entry points right behind them.
        let pid = |n: usize| (u16::from(out[n * 192 + 5] & 0x1F) << 8) | u16::from(out[n * 192 + 6]);
        assert_eq!((0..5).map(pid).collect::<Vec<_>>(), vec![0, 0x100, 0x1F, 0x1001, 0x1011]);
        assert_eq!(ep[0], EpEntry { pts: BASE_PTS as u64, spn: 4, len: (6 + 1) * 192 });
        // Arrival times rise; the PCR packet's equals its PCR (the first PCR is 500 ms before the first PTS).
        let ats = |n: usize| u32::from_be_bytes(out[n * 192..n * 192 + 4].try_into().unwrap());
        assert!((1..packets as usize).all(|n| ats(n) >= ats(n - 1)));
        assert_eq!(ats(3) as i64, ((BASE_PTS - VBV_LEN) * 300) & 0x3FFF_FFFF);
        // The padding is null packets on PID 0x1FFF.
        assert_eq!(pid(packets as usize - 1), 0x1FFF);
    }

    #[test]
    fn only_core_audio_packets_carry_transport_priority() {
        let streams = vec![Stream { pid: bd_clip::VIDEO_PID, codec: Codec::H264, lang: *b"und", attr: 0x61, es_info: vec![] }];
        let mut out = Vec::new();
        {
            let mut p = Packetizer::new(&mut out, streams);
            let payload = [&[0, 0, 0, 1, 0x67][..], &[0, 0, 1, 0x65], &[0xAA; 500]].concat();
            p.au(&Au { pid: bd_clip::VIDEO_PID, kind: Kind::Video { idr: true }, pts: BASE_PTS, dts: BASE_PTS - 7508, dur: 3754, payload }).unwrap();
            let audio = |kind, len| Au { pid: bd_clip::AUDIO_PID, kind, pts: BASE_PTS, dts: BASE_PTS, dur: 960, payload: vec![0x55; len] };
            p.au(&audio(Kind::CoreAudio, 400)).unwrap();
            p.au(&audio(Kind::AudioExtension, 300)).unwrap();
            p.au(&audio(Kind::TrueHdCore, 400)).unwrap();
            p.au(&Au { pid: bd_clip::AUDIO_PID + 1, kind: Kind::Private, pts: BASE_PTS, dts: BASE_PTS, dur: 450, payload: vec![0x66; 300] }).unwrap();
            p.finish().unwrap();
        }
        // (PID, transport_priority) of every packet, then per PES (the extension starts the second run on 0x1100).
        let flags: Vec<(u16, bool)> = out.chunks(192).map(|p| ((u16::from(p[5] & 0x1F) << 8) | u16::from(p[6]), p[5] & 0x20 != 0)).collect();
        let core: Vec<bool> = flags.iter().filter(|f| f.0 == bd_clip::AUDIO_PID).map(|f| f.1).collect();
        assert_eq!(core, [true, true, true, false, false, true, true, true], "core packets (also TrueHD's AC-3 core) with priority, extension packets without");
        assert!(flags.iter().filter(|f| f.0 != bd_clip::AUDIO_PID).all(|f| !f.1), "video, LPCM, PSI, PCR and padding without");
    }

    fn push_bits(v: &mut Vec<u8>, bit_pos: &mut usize, val: u64, n: usize) {
        for i in (0..n).rev() {
            let byte = *bit_pos / 8;
            if byte >= v.len() {
                v.push(0);
            }
            if (val >> i) & 1 != 0 {
                v[byte] |= 1 << (7 - (*bit_pos % 8));
            }
            *bit_pos += 1;
        }
    }

    fn synthetic_dts_hd_frame(core_len: usize, hd_rate_code: u64, hd_channels: u8) -> Vec<u8> {
        let mut f = vec![0u8; core_len];
        let mut p = 0;
        push_bits(&mut f, &mut p, 0x7FFE_8001, 32); // core sync
        push_bits(&mut f, &mut p, 1, 1); // FTYPE
        push_bits(&mut f, &mut p, 31, 5); // SHORT
        push_bits(&mut f, &mut p, 0, 1); // CPF
        push_bits(&mut f, &mut p, 15, 7); // NBLKS = 15 -> 512 core samples
        push_bits(&mut f, &mut p, (core_len - 1) as u64, 14); // FSIZE
        push_bits(&mut f, &mut p, 9, 6); // AMODE = 9 (5 ch)
        push_bits(&mut f, &mut p, 13, 4); // SFREQ = 13 (48 kHz)
        push_bits(&mut f, &mut p, 0, 15); // RATE, MIX, DYNF, TIMEF, AUXF, HDCD, EXT_AUDIO_ID, EXT_AUDIO, ASPF
        push_bits(&mut f, &mut p, 1, 2); // LFF = 1 (LFE present -> 6 ch core)

        let mut ex = Vec::new();
        let mut ep = 0;
        push_bits(&mut ex, &mut ep, 0x6458_2025, 32); // ExSS sync
        push_bits(&mut ex, &mut ep, 0, 8); // reserved
        push_bits(&mut ex, &mut ep, 0, 2); // nuExtSSIndex
        push_bits(&mut ex, &mut ep, 0, 1); // bHeaderSizeType = 0 (8/16 bits)
        push_bits(&mut ex, &mut ep, 20, 8); // nuExtSSHeaderSize
        push_bits(&mut ex, &mut ep, 64, 16); // nuExtSSFsize
        push_bits(&mut ex, &mut ep, 1, 1); // bStaticFieldsPresent
        push_bits(&mut ex, &mut ep, 2, 2); // nuRefClockCode = 48 kHz
        push_bits(&mut ex, &mut ep, 0, 3); // nuExSSFrameDurationCode
        push_bits(&mut ex, &mut ep, 0, 1); // bTimeStampFlag
        push_bits(&mut ex, &mut ep, 0, 3); // nuNumAudioPres = 0 (1 presentation)
        push_bits(&mut ex, &mut ep, 0, 3); // nuNumAssets = 0 (1 asset)
        push_bits(&mut ex, &mut ep, 1, 1); // nuActiveExSSMask[0]
        push_bits(&mut ex, &mut ep, 1, 8); // nuActiveAssetMask[0][0]
        push_bits(&mut ex, &mut ep, 0, 1); // bMixMetadataEnbl = 0
        push_bits(&mut ex, &mut ep, 16, 9); // nuAssetDescriptFsize
        push_bits(&mut ex, &mut ep, 0, 3); // nuAssetIndex
        push_bits(&mut ex, &mut ep, 0, 1); // bAssetTypeDescrPresent
        push_bits(&mut ex, &mut ep, 0, 1); // bLanguageDescrPresent
        push_bits(&mut ex, &mut ep, 0, 1); // bInfoTextPresent
        push_bits(&mut ex, &mut ep, 23, 5); // nuBitResolution = 24-bit
        push_bits(&mut ex, &mut ep, hd_rate_code, 4); // nuMaxSampleRate
        push_bits(&mut ex, &mut ep, (hd_channels - 1) as u64, 8); // nuTotalNumChs
        f.extend(ex);
        f
    }

    #[test]
    fn dts_hd_exss_header_and_clock() {
        // 96 kHz 7.1 (rate code 13 = 96000 Hz, 8 ch) over a 48 kHz 5.1 core.
        let frame = synthetic_dts_hd_frame(100, 13, 8);
        let (info, samples) = dts_info(&frame).unwrap();
        assert_eq!((info.channels, info.rate, samples), (8, 96_000, 1024));

        // 192 kHz 5.1 (rate code 14 = 192000 Hz, 6 ch).
        let frame_192 = synthetic_dts_hd_frame(100, 14, 6);
        let (info_192, samples_192) = dts_info(&frame_192).unwrap();
        assert_eq!((info_192.channels, info_192.rate, samples_192), (6, 192_000, 2048));

        // AudioClock advances by 960 ticks (10.667 ms) per 512-core-sample frame even at 96 kHz.
        let mut clock = AudioClock::new(Codec::DtsHdMa);
        let au1 = clock.au(Pes { pts: Some(0), dts: None, payload: frame.clone() }, bd_clip::AUDIO_PID).unwrap();
        let au2 = clock.au(Pes { pts: Some(0), dts: None, payload: frame }, bd_clip::AUDIO_PID).unwrap();
        assert_eq!(au1[0].kind, Kind::CoreAudio);
        assert_eq!((au1[0].pts, au1[0].dur), (BASE_PTS, 960));
        // Core and extension substream are separate PES with the same PTS (extension 0x71 / 0x72).
        assert_eq!((au1.len(), au1[1].kind, au1[1].pts), (2, Kind::AudioExtension, BASE_PTS));
        assert_eq!((au1[0].payload.len(), &au1[1].payload[..4]), (100, &[0x64, 0x58, 0x20, 0x25][..]));
        assert_eq!(pes_bytes(&au1[1])[14..17], [0x01, 0x81, 0x72]);
        assert_eq!((au2[0].pts, au2[0].dur), (BASE_PTS + 960, 960));

        // Stream attributes & PMT coding types for 0x85 / 0x86.
        let ma_stream = audio_stream(bd_clip::AUDIO_PID, Codec::DtsHdMa, *b"eng", info);
        assert_eq!((ma_stream.codec.coding_type(), ma_stream.attr, ma_stream.es_info.as_slice()), (0x86, 0x64, &[][..]));
        let hr_stream = audio_stream(bd_clip::AUDIO_PID + 1, Codec::DtsHdHr, *b"deu", AudioInfo { channels: 8, rate: 48_000, descriptor_tail: [0; 4] });
        assert_eq!((hr_stream.codec.coding_type(), hr_stream.attr, hr_stream.es_info.as_slice()), (0x85, 0x61, &[][..]));
    }

    #[test]
    fn truehd_access_units_get_one_pes_each() {
        // A 12-byte unit with a major sync (rate nibble 1 = 96 kHz), then a 4-byte one split across
        // two ffmpeg packets.
        let au1 = [0x00, 0x06, 0, 0, 0xF8, 0x72, 0x6F, 0xBA, 0x10, 0, 0, 0];
        let mut clock = AudioClock::new(Codec::TrueHd);
        let a = clock.au(Pes { pts: Some(0), dts: None, payload: [&au1[..], &[0x00, 0x02]].concat() }, bd_clip::AUDIO_PID).unwrap();
        let b = clock.au(Pes { pts: Some(0), dts: None, payload: vec![0xAA, 0xBB] }, bd_clip::AUDIO_PID).unwrap();
        assert_eq!((a.len(), a[0].payload.as_slice(), a[0].kind, a[0].pts), (1, &au1[..], Kind::AudioExtension, BASE_PTS));
        assert_eq!((b.len(), b[0].payload.as_slice(), b[0].pts, b[0].dur), (1, &[0x00, 0x02, 0xAA, 0xBB][..], BASE_PTS + 75, 75));
        assert_eq!(clock.info.map(|i| i.rate), Some(96_000));
        // The core: extension 0x76 with transport_priority, like tsMuxeR's.
        let core = Au { pid: bd_clip::AUDIO_PID, kind: Kind::TrueHdCore, pts: BASE_PTS, dts: BASE_PTS, dur: 2880, payload: vec![0; 10] };
        assert_eq!(pes_bytes(&core)[14..17], [0x01, 0x81, 0x76]);
    }

    fn ts_of_aus(aus: &[(i64, Vec<u8>)]) -> Vec<u8> {
        let mut ts = Vec::new();
        for (pts, payload) in aus {
            let mut pes = vec![0, 0, 1, 0xE0, 0, 0, 0x80, 0x80, 5];
            let p = *pts as u64;
            pes.extend([
                0x21 | (((p >> 30) & 7) as u8) << 1,
                ((p >> 22) & 0xFF) as u8,
                0x01 | (((p >> 15) & 0x7F) as u8) << 1,
                ((p >> 7) & 0xFF) as u8,
                0x01 | ((p & 0x7F) as u8) << 1,
            ]);
            pes.extend(payload);
            let mut off = 0;
            let mut first = true;
            while off < pes.len() {
                let mut pkt = [0xFFu8; 188];
                pkt[0] = 0x47;
                pkt[1] = if first { 0x41 } else { 0x01 };
                pkt[2] = 0x00; // PID 0x100
                let left = pes.len() - off;
                if left >= 184 {
                    pkt[3] = 0x10;
                    pkt[4..].copy_from_slice(&pes[off..off + 184]);
                    off += 184;
                } else {
                    pkt[3] = 0x30;
                    let pad = 184 - left - 1;
                    pkt[4] = pad as u8;
                    if pad > 0 {
                        pkt[5] = 0x00;
                        pkt[6..5 + pad].fill(0xFF);
                    }
                    pkt[5 + pad..].copy_from_slice(&pes[off..]);
                    off = pes.len();
                }
                ts.extend_from_slice(&pkt);
                first = false;
            }
        }
        ts
    }

    fn interlaced_sps_nal() -> Vec<u8> {
        let mut w = h264::BitWriter::default();
        w.u(100, 8);
        w.u(0, 8);
        w.u(41, 8);
        w.ue(0);
        w.ue(1);
        w.ue(0);
        w.ue(0);
        w.bit(false);
        w.bit(false);
        w.ue(0); // log2_max_frame_num_minus4
        w.ue(0);
        w.ue(2);
        w.ue(4);
        w.bit(false);
        w.ue(119);
        w.ue(33);
        w.bit(false); // frame_mbs_only = 0
        w.bit(false); // mb_adaptive_frame_field = 0
        w.bit(true);
        w.bit(false);
        w.bit(false); // no VUI
        let mut nal = vec![0x67];
        nal.extend(h264::escape(&w.finish()));
        nal
    }

    fn field_au(sps: Option<&[u8]>, idr: bool, pad_bytes: usize) -> Vec<u8> {
        let mut w = h264::BitWriter::default();
        w.ue(0);
        w.ue(if idr { 7 } else { 5 });
        w.ue(0);
        w.u(0, 4);
        w.bit(true); // field_pic_flag = 1
        w.bit(false); // bottom_field_flag = 0
        let mut out = Vec::new();
        if let Some(s) = sps {
            out.extend([0, 0, 0, 1]);
            out.extend(s);
        }
        out.extend([0, 0, 0, 1, if idr { 0x65 } else { 0x41 }]);
        out.extend(h264::escape(&w.finish()));
        out.resize(out.len() + pad_bytes, 0xAA);
        out
    }

    #[test]
    fn scan_video_supports_field_coded_interlaced_without_timing() {
        let sps = interlaced_sps_nal();
        // 50 fields at 25i (= 25 frames = 1.0 s), IDR at field 0 only.
        let aus: Vec<(i64, Vec<u8>)> = (0..50)
            .map(|i| (i * 1800, field_au((i == 0).then_some(&sps), i == 0, 200)))
            .collect();
        let ts = ts_of_aus(&aus);
        let scan = scan_video(ts.as_slice(), (25, 1), (40_000_000, 30_000_000)).unwrap().expect("scans without pre-existing timing");
        assert!(scan.interlaced);
        assert!(scan.needs_timing);
        assert_eq!(scan.pictures, 50);
        assert_eq!(scan.max_idr_gap, 25);
        assert_eq!(scan.issue(25), None);
        assert!(scan.issue(24).is_some());

        // Overflow in a field-coded stream is caught by the VBV check.
        let big: Vec<(i64, Vec<u8>)> = (0..4)
            .map(|i| (i * 1800, field_au((i == 0).then_some(&sps), i == 0, 60_000)))
            .collect();
        let scan_ov = scan_video(ts_of_aus(&big).as_slice(), (25, 1), (1_000_000, 500_000)).unwrap().unwrap();
        assert!(scan_ov.overflow.is_some());
        assert!(scan_ov.issue(25).is_some());

        // VideoClock + TimingRepair advances DTS by half a frame (1800 ticks at 25i) per field.
        let mut clock = VideoClock {
            n: 0,
            half_n: 0,
            pts0: None,
            delay: 0,
            dur: 3600.0,
            fps: (25, 1),
            vbv: Some((40_000_000, 30_000_000)),
            sps: None,
            repair: None,
        };
        let a0 = clock.au(Pes { pts: Some(0), dts: Some(0), payload: aus[0].1.clone() }, bd_clip::VIDEO_PID).unwrap();
        let a1 = clock.au(Pes { pts: Some(1800), dts: Some(1800), payload: aus[1].1.clone() }, bd_clip::VIDEO_PID).unwrap();
        assert_eq!((a0.dts, a1.dts, a0.dur), (BASE_PTS, BASE_PTS + 1800, 1800));
    }

    /// Hands out `ts` and notes the `.m2ts` size once nearly all input is consumed.
    struct Probe<'a> {
        ts: &'a [u8],
        m2ts: PathBuf,
        size_near_end: Option<u64>,
    }

    impl Read for Probe<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.ts.len() < 188 * 100 && self.size_near_end.is_none() {
                self.size_near_end = Some(std::fs::metadata(&self.m2ts).map_or(0, |m| m.len()));
            }
            self.ts.read(buf)
        }
    }

    #[test]
    fn short_audio_track_does_not_hold_back_video() {
        let sps = interlaced_sps_nal();
        // 30 s of 25i video (1500 fields, ~9 MB) and only 2 s of AC-3 (63 frames of 32 ms).
        let mut units: Vec<(i64, bool, Vec<u8>)> = (0..1500).map(|i| (i * 1800, true, field_au((i % 50 == 0).then_some(&sps), i % 50 == 0, 6000))).collect();
        let mut ac3 = unhex("0b77fe95144043e106f46370");
        ac3.resize(768, 0);
        units.extend((0..63).map(|i| (i * 2880, false, ac3.clone())));
        units.sort_by_key(|u| (u.0, !u.1));
        let mut ts = Vec::new();
        for (pts, video, payload) in units {
            let mut chunk = ts_of_aus(&[(pts, payload)]);
            if !video {
                chunk.chunks_mut(188).for_each(|p| p[2] = 0x01); // PID 0x101 = first audio track
            }
            ts.extend(chunk);
        }

        let dir = std::env::temp_dir().join(format!("bdmux-short-audio-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let job = MuxJob {
            mkv: PathBuf::new(),
            video: VideoSpec { fps: (25, 1), width: 1920, interlaced: true, copy_vbv: None },
            audio: vec![(Codec::Ac3, *b"eng")],
            subs: Vec::new(),
            chapters: Vec::new(),
            number: 0,
            still: false,
            bdmv: dir.join("BDMV"),
            duration_secs: 30.0,
        };
        let mut probe = Probe { ts: &ts, m2ts: dir.join("BDMV/STREAM/00000.m2ts"), size_near_end: None };
        let summary = job.mux(&mut probe).unwrap();
        // Video past the audio's end was written while ffmpeg was still delivering, not buffered:
        // more than the 4 MiB write buffer reached the file.
        assert!(probe.size_near_end.unwrap() > 4 << 20, "{:?}", probe.size_near_end);

        let out = std::fs::read(dir.join("BDMV/STREAM/00000.m2ts")).unwrap();
        let starts = |pid: u16| out.chunks(bd_clip::PACKET).filter(|p| p[5] & 0x40 != 0 && (p[5] as u16 & 0x1F) << 8 | p[6] as u16 == pid).count();
        assert_eq!((summary.pictures, starts(bd_clip::VIDEO_PID), starts(bd_clip::AUDIO_PID)), (1500, 1500, 63));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
