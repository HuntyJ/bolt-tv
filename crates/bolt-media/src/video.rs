//! Video decoding for broadcast codecs.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};

use rust_h264::nal::{self as avc, NalUnitType, parse_sps_info};
use rust_h264::threading::ThreadedDecoder;

use crate::shape;
use crate::ts::Codec;

#[derive(Debug, Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// 4:2:0 planes: one byte per sample, or two (little endian) above 8 bits.
    pub planes: [Vec<u8>; 3],
    pub bit_depth: u8,
    pub interlaced: bool,
    /// For interlaced video: the lower field comes first.
    pub lower_first: bool,
    /// Width over height as it should be shown, when the stream says so.
    pub aspect: Option<f32>,
    /// 90 kHz ticks.
    pub pts: Option<i64>,
}

/// Decodes one access unit at a time, returning frames in display order.
pub trait VideoDecoder: Send {
    fn decode(&mut self, data: &[u8], pts: Option<i64>, out: &mut Vec<Frame>);
    fn flush(&mut self, out: &mut Vec<Frame>);
    /// Pieces of the stream that could not be decoded.
    fn errors(&self) -> u64;
}

/// Returns `None` when there is no decoder for `codec` yet.
pub fn decoder(codec: Codec) -> Option<Box<dyn VideoDecoder>> {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(2, 6));
    match codec {
        Codec::H264 => Some(Box::new(H264::new(threads))),
        Codec::Hevc => Some(Box::new(Hevc::new(threads))),
        Codec::Mpeg2Video => Some(Box::new(Mpeg2::default())),
        _ => None,
    }
}

/// Reunites frames with timestamps, for decoders that do not carry them.
///
/// Frames leave in display order, which is timestamp order, so each frame takes
/// the smallest timestamp outstanding. A lost picture or timestamp would shift
/// every later frame, so each match is checked against the picture order count.
/// How many timestamps are outstanding says nothing: with several threads that
/// depends on how busy the computer is.
#[derive(Default)]
struct Timestamps {
    waiting: BinaryHeap<Reverse<i64>>,
    /// Timestamps of pictures that restart the order count.
    restarts: VecDeque<i64>,
    /// Order count and timestamp of the last frame.
    last: Option<(i32, i64)>,
    /// Order count and timestamp steps between recent frames.
    step: Option<(i64, i64)>,
    /// Frames in a row that agreed with `step`, and that did not.
    steady: u32,
    odd: u32,
}

impl Timestamps {
    /// Agreeing frames needed before `step` is trusted.
    const STEADY: u32 = 3;
    /// Disagreeing frames after which the frame rate must have changed.
    const ODD: u32 = 8;
    const SECOND: i64 = 90_000;

    fn push(&mut self, pts: i64, restart: bool) {
        self.waiting.push(Reverse(pts));
        if restart {
            self.restarts.push_back(pts);
        }
    }

    fn next(&self) -> Option<i64> {
        self.waiting.peek().map(|Reverse(pts)| *pts)
    }

    fn drop_before(&mut self, pts: i64) {
        while self.next().is_some_and(|next| next < pts) {
            self.waiting.pop();
        }
    }

    /// The timestamp of the next frame, whose picture order count is `order`.
    fn pop(&mut self, order: i32) -> Option<i64> {
        let Some((last_order, last_pts)) = self.last else {
            let pts = self.waiting.pop()?.0;
            self.last = Some((order, pts));
            return Some(pts);
        };
        let orders = i64::from(order) - i64::from(last_order);
        let pts = if orders > 0 {
            self.pop_expected(orders, last_pts)
        } else {
            while self.restarts.front().is_some_and(|pts| *pts <= last_pts) {
                self.restarts.pop_front();
            }
            if let Some(start) = self.restarts.front().copied()
                && start - last_pts < Self::SECOND
            {
                self.restarts.pop_front();
                self.drop_before(start);
            }
            self.waiting.pop().map(|Reverse(pts)| pts)
        }?;
        self.last = Some((order, pts));
        Some(pts)
    }

    fn pop_expected(&mut self, orders: i64, last_pts: i64) -> Option<i64> {
        if let Some((step_orders, step_pts)) = self.step
            && self.steady >= Self::STEADY
        {
            let expected = last_pts + orders * step_pts / step_orders;
            let near = |pts: i64| (pts - expected).abs() < step_pts / 2;
            if self.next().is_some_and(near) {
                self.odd = 0;
            } else {
                self.odd += 1;
                if self.odd > Self::ODD {
                    (self.step, self.steady, self.odd) = (None, 0, 0);
                } else if self.waiting.iter().any(|Reverse(pts)| near(*pts)) {
                    // Pictures that gave no frame left their timestamps behind.
                    self.drop_before(expected - step_pts / 2);
                } else if self.next().is_none_or(|next| next > expected) {
                    // This frame's own timestamp was lost.
                    return Some(expected);
                }
            }
            return self.waiting.pop().map(|Reverse(pts)| pts);
        }
        let pts = self.waiting.pop()?.0;
        let step = (orders, pts - last_pts);
        // Frame rates such as 59.94 give steps that differ by rounding.
        let agrees = self
            .step
            .is_some_and(|(o, p)| o == step.0 && (p - step.1).abs() <= 2);
        if agrees {
            self.steady += 1;
        } else {
            self.steady = 0;
            self.step = (step.1 > 0).then_some(step);
        }
        Some(pts)
    }
}

/// Finds a clean starting point. After joining mid-stream, the first key frame
/// can be followed by frames that display before it and need earlier data.
#[derive(Default)]
struct Start {
    begun: bool,
    pts: Option<i64>,
}

impl Start {
    /// Whether to decode this unit.
    fn accept(&mut self, key: bool, pts: Option<i64>) -> bool {
        if !self.begun && key {
            self.begun = true;
            self.pts = pts;
        }
        self.begun
    }

    /// Whether the frame at `pts` is complete.
    fn shows(&self, pts: Option<i64>) -> bool {
        !matches!((self.pts, pts), (Some(start), Some(pts)) if pts < start)
    }
}

struct H264 {
    decoder: ThreadedDecoder,
    timestamps: Timestamps,
    start: Start,
    interlaced: bool,
    aspect: Option<f32>,
    fields: Fields,
    errors: u64,
}

impl H264 {
    fn new(threads: usize) -> Self {
        Self {
            decoder: ThreadedDecoder::new(threads),
            timestamps: Timestamps::default(),
            start: Start::default(),
            interlaced: false,
            aspect: None,
            fields: Fields::default(),
            errors: 0,
        }
    }

    fn emit(&mut self, frames: Vec<rust_h264::decoder::Frame>, out: &mut Vec<Frame>) {
        for f in frames {
            let pts = self.timestamps.pop(f.pic_order_cnt);
            if self.start.shows(pts) {
                out.push(Frame {
                    width: f.width,
                    height: f.height,
                    planes: [f.y, f.u, f.v],
                    bit_depth: f.bit_depth,
                    interlaced: self.interlaced,
                    lower_first: false,
                    aspect: self.aspect,
                    pts,
                });
            }
        }
    }
}

/// Recognises the second field of a frame, which can arrive as its own unit,
/// half a frame later. The shortest whole frame of interlaced video is 3003
/// ticks.
#[derive(Default)]
struct Fields {
    /// Timestamp of the last unit, unless it completed a pair.
    first: Option<i64>,
}

impl Fields {
    fn is_second(&mut self, interlaced: bool, pts: i64) -> bool {
        let second = interlaced
            && self
                .first
                .is_some_and(|first| (1..=2000).contains(&(pts - first)));
        // The next frame is also half a frame after a second field, so a
        // completed pair must not be compared with what follows it.
        self.first = (!second).then_some(pts);
        second
    }
}

impl VideoDecoder for H264 {
    fn decode(&mut self, data: &[u8], pts: Option<i64>, out: &mut Vec<Frame>) {
        let nals = avc::parse_annex_b(data);
        let has_sps = nals.iter().any(|n| n.nal_unit_type == NalUnitType::Sps);
        // Broadcasters repeat the sequence header at every point where decoding
        // can begin, whether or not that picture is an IDR.
        if !self.start.accept(has_sps, pts) {
            return;
        }
        for sps in nals.iter().filter(|n| n.nal_unit_type == NalUnitType::Sps) {
            if let Ok(info) = parse_sps_info(sps) {
                self.interlaced = !info.progressive;
                self.aspect = shape::h264_sample(&sps.rbsp)
                    .and_then(|sample| shape::aspect((info.width, info.height), sample));
            }
        }
        if let Some(pts) = pts
            && !self.fields.is_second(self.interlaced, pts)
        {
            let restart = nals
                .iter()
                .any(|n| n.nal_unit_type == NalUnitType::SliceIdr);
            self.timestamps.push(pts, restart);
        }
        for nal in &nals {
            match self.decoder.decode_nal(nal) {
                Ok(frames) => self.emit(frames, out),
                Err(_) => self.errors += 1,
            }
        }
    }

    fn flush(&mut self, out: &mut Vec<Frame>) {
        let frames = self.decoder.flush();
        self.emit(frames, out);
    }

    fn errors(&self) -> u64 {
        self.errors
    }
}

struct Hevc {
    decoder: rust_h265::Decoder,
    timestamps: Timestamps,
    start: Start,
    errors: u64,
}

impl Hevc {
    fn new(threads: usize) -> Self {
        Self {
            decoder: rust_h265::Decoder::new()
                .with_display_order()
                .with_threads(threads),
            timestamps: Timestamps::default(),
            start: Start::default(),
            errors: 0,
        }
    }

    fn emit(&mut self, f: rust_h265::Frame, out: &mut Vec<Frame>) {
        let pts = self.timestamps.pop(f.pic_order_cnt);
        if f.chroma_format_idc == 1 && self.start.shows(pts) {
            out.push(Frame {
                width: f.width,
                height: f.height,
                planes: [f.y, f.u, f.v].map(plane_bytes),
                bit_depth: f.bit_depth,
                interlaced: false,
                lower_first: false,
                aspect: None,
                pts,
            });
        }
    }
}

fn plane_bytes(plane: rust_h265::PixelData) -> Vec<u8> {
    match plane {
        rust_h265::PixelData::U8(p) => p,
        rust_h265::PixelData::U16(p) => p.iter().flat_map(|s| s.to_le_bytes()).collect(),
    }
}

/// Whether an Annex B unit holds a picture of one of these types. Decoding can
/// begin at 16 to 21, of which 16 to 20 restart the picture order count.
fn hevc_has_picture(data: &[u8], types: std::ops::RangeInclusive<u8>) -> bool {
    data.windows(4)
        .any(|w| w[..3] == [0, 0, 1] && types.contains(&(w[3] >> 1 & 0x3f)))
}

impl VideoDecoder for Hevc {
    fn decode(&mut self, data: &[u8], pts: Option<i64>, out: &mut Vec<Frame>) {
        if !self.start.accept(hevc_has_picture(data, 16..=21), pts) {
            return;
        }
        if !self.start.shows(pts) {
            // The decoder skips pictures that need data from before the start,
            // which would leave their timestamps behind.
            return;
        }
        if let Some(pts) = pts {
            self.timestamps.push(pts, hevc_has_picture(data, 16..=20));
        }
        for nal in rust_h265::parse_annex_b(data) {
            match self.decoder.decode_nal(&nal) {
                Ok(Some(frame)) => self.emit(frame, out),
                Ok(None) => {}
                Err(_) => self.errors += 1,
            }
            while let Some(frame) = self.decoder.next_output() {
                self.emit(frame, out);
            }
        }
        while self.decoder.next_error().is_some() {
            self.errors += 1;
        }
    }

    fn flush(&mut self, out: &mut Vec<Frame>) {
        while let Some(frame) = self.decoder.flush() {
            self.emit(frame, out);
        }
    }

    fn errors(&self) -> u64 {
        self.errors
    }
}

#[derive(Default)]
struct Mpeg2 {
    decoder: filmcraft_mpeg2v::Decoder,
    start: Start,
    /// When the next frame is due if the stream does not say.
    next: Option<i64>,
    errors: u64,
}

impl Mpeg2 {
    /// Stands for a missing timestamp, as the decoder carries a plain number.
    const NONE: i64 = i64::MIN;

    /// The timestamp of a frame. Broadcasters may leave timestamps out, and a
    /// second picture in one unit repeats the first one's.
    fn time(&mut self, pts: i64, rate: Option<(u32, u32)>, extra_field: bool) -> Option<i64> {
        let pts = match self.next {
            Some(next) if pts < next - Self::EARLY => next,
            _ if pts == Self::NONE => return None,
            _ => pts,
        };
        let (frames, seconds) = rate.filter(|r| r.0 > 0).unwrap_or((25, 1));
        let field = 45_000 * i64::from(seconds) / i64::from(frames);
        self.next = Some(pts + field * if extra_field { 3 } else { 2 });
        Some(pts)
    }

    /// Timestamps may come this much before they are due through rounding.
    const EARLY: i64 = 900;

    fn emit(&mut self, pictures: Vec<filmcraft_mpeg2v::Picture>, out: &mut Vec<Frame>) {
        for p in pictures {
            let pts = self.time(p.pts, p.info.frame_rate, p.repeat_first_field);
            if p.chroma != filmcraft_mpeg2v::ChromaFormat::Yuv420 || !self.start.shows(pts) {
                continue;
            }
            let aspect = p.info.dar.unwrap_or((
                p.width.saturating_mul(p.info.sar.0),
                p.height.saturating_mul(p.info.sar.1),
            ));
            out.push(Frame {
                width: p.width,
                height: p.height,
                bit_depth: 8,
                interlaced: !p.progressive_frame,
                lower_first: !p.progressive_frame && !p.top_field_first,
                aspect: (aspect.0 > 0 && aspect.1 > 0).then_some(aspect.0 as f32 / aspect.1 as f32),
                pts,
                planes: [p.y, p.cb, p.cr],
            });
        }
    }
}

impl VideoDecoder for Mpeg2 {
    fn decode(&mut self, data: &[u8], pts: Option<i64>, out: &mut Vec<Frame>) {
        // Broadcasters repeat the sequence header before each key picture.
        let key = data.windows(4).any(|w| w == [0, 0, 1, 0xb3]);
        if !self.start.accept(key, pts) {
            return;
        }
        match self.decoder.decode(data, pts.unwrap_or(Self::NONE)) {
            Ok(pictures) => self.emit(pictures, out),
            Err(_) => self.errors += 1,
        }
    }

    fn flush(&mut self, out: &mut Vec<Frame>) {
        let pictures = self.decoder.flush();
        self.emit(pictures, out);
    }

    fn errors(&self) -> u64 {
        self.errors + self.decoder.errors() as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: i64 = 3600;

    /// Decodes `count` pictures in display order, with `behind` still in the
    /// decoder at each step, and returns the wrong timestamps. `lost` pictures
    /// give no frame, and `unstamped` ones come without a timestamp.
    fn mismatches(
        count: i64,
        behind: impl Fn(i64) -> usize,
        restart_every: i64,
        lost: &[i64],
        unstamped: &[i64],
    ) -> Vec<(i64, Option<i64>)> {
        let mut t = Timestamps::default();
        let mut decoding = VecDeque::new();
        let mut wrong = Vec::new();
        for n in 0..count {
            if !unstamped.contains(&n) {
                t.push(n * FRAME, n % restart_every == 0);
            }
            if !lost.contains(&n) {
                decoding.push_back(n);
            }
            while decoding.len() > behind(n) {
                let frame = decoding.pop_front().unwrap();
                let pts = t.pop((frame % restart_every) as i32 * 2);
                if pts != Some(frame * FRAME) {
                    wrong.push((frame, pts));
                }
            }
        }
        wrong
    }

    #[test]
    fn frames_take_timestamps_in_display_order() {
        let mut t = Timestamps::default();
        for pts in [0, 300, 100, 200] {
            t.push(pts, false);
        }
        assert_eq!(
            [t.pop(0), t.pop(2), t.pop(4)],
            [Some(0), Some(100), Some(200)]
        );
    }

    #[test]
    fn timestamps_do_not_depend_on_how_far_behind_the_decoder_is() {
        // The computer becomes busy after a while.
        let behind = |n| if n < 300 { 4 } else { 9 };
        assert_eq!(mismatches(1500, behind, i64::MAX, &[], &[]), []);
        assert_eq!(mismatches(1500, behind, 32, &[], &[]), []);
    }

    #[test]
    fn recovers_from_pictures_that_gave_no_frame() {
        assert_eq!(mismatches(200, |_| 6, i64::MAX, &[90, 91, 120], &[]), []);
        // Lost just before the order count restarts, which hides the gap.
        assert_eq!(mismatches(200, |_| 6, 32, &[62, 63, 100], &[]), []);
    }

    #[test]
    fn recovers_from_a_missing_timestamp() {
        assert_eq!(mismatches(200, |_| 6, i64::MAX, &[], &[90, 120]), []);
    }

    #[test]
    fn accepts_a_new_frame_rate() {
        let mut t = Timestamps::default();
        let mut pts = 0;
        for n in 0..100 {
            pts += if n < 50 {
                3600
            } else {
                1501 + i64::from(n % 2)
            };
            t.push(pts, false);
            let found = t.pop(n * 2);
            if !(50..70).contains(&n) {
                assert_eq!(found, Some(pts), "frame {n}");
            }
        }
    }

    #[test]
    fn starts_at_a_key_frame_and_hides_what_precedes_it() {
        let mut s = Start::default();
        assert!(!s.accept(false, Some(10)));
        assert!(s.accept(true, Some(50)));
        assert!(s.accept(false, Some(30)));
        assert!(!s.shows(Some(30)));
        assert!(s.shows(Some(50)));
        assert!(s.shows(None));
    }

    #[test]
    fn recognises_second_fields() {
        let seconds = |interlaced, units: &[i64]| -> Vec<bool> {
            let mut fields = Fields::default();
            units
                .iter()
                .map(|pts| fields.is_second(interlaced, *pts))
                .collect()
        };
        assert_eq!(seconds(true, &[3600, 5400]), [false, true]);
        assert_eq!(seconds(true, &[3600, 7200, 3600]), [false; 3]);
        // A frame straight after a pair is not part of it, whether it comes as
        // one unit or two.
        assert_eq!(
            seconds(true, &[0, 1800, 3600, 7200, 9000, 10800, 12600]),
            [false, true, false, false, true, false, true]
        );
        // 720p50 frames are as close together as fields.
        assert_eq!(seconds(false, &[3600, 5400]), [false, false]);
    }

    #[test]
    fn mpeg2_fills_in_missing_and_repeated_timestamps() {
        let mut d = Mpeg2::default();
        let rate = Some((25, 1));
        assert_eq!(d.time(Mpeg2::NONE, rate, false), None);
        assert_eq!(d.time(1000, rate, false), Some(1000));
        assert_eq!(d.time(Mpeg2::NONE, rate, false), Some(4600));
        assert_eq!(d.time(4600, rate, false), Some(8200));
        // Slightly early is only rounding, and later is a gap.
        assert_eq!(d.time(11_799, rate, true), Some(11_799));
        assert_eq!(d.time(Mpeg2::NONE, rate, false), Some(17_199));
        assert_eq!(d.time(90_000, rate, false), Some(90_000));
    }

    #[test]
    fn finds_hevc_key_pictures() {
        assert!(hevc_has_picture(&[0, 0, 0, 1, 19 << 1, 1, 0], 16..=21));
        assert!(!hevc_has_picture(&[0, 0, 0, 1, 1 << 1, 1, 0], 16..=21));
    }
}
