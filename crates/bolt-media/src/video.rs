//! Video decoding for broadcast codecs.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use rust_h264::nal::{self as avc, NalUnitType, parse_sps_info};
use rust_h264::threading::ThreadedDecoder;

use crate::ts::Codec;

#[derive(Debug, Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// 4:2:0 planes: one byte per sample, or two (little endian) above 8 bits.
    pub planes: [Vec<u8>; 3],
    pub bit_depth: u8,
    pub interlaced: bool,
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
        _ => None,
    }
}

/// Reunites frames with timestamps, for decoders that do not carry them.
///
/// Frames leave in display order, which is timestamp order, so each frame takes
/// the smallest timestamp outstanding.
#[derive(Default)]
struct Timestamps {
    waiting: BinaryHeap<Reverse<i64>>,
    /// Fewest timestamps ever left waiting after a frame, and recently.
    fewest: Option<usize>,
    recent: usize,
    outputs: u32,
}

impl Timestamps {
    /// Longer than the gap between key frames, where decoders catch up.
    const WINDOW: u32 = 250;

    fn push(&mut self, pts: i64) {
        self.waiting.push(Reverse(pts));
    }

    fn pop(&mut self) -> Option<i64> {
        let pts = self.waiting.pop().map(|Reverse(pts)| pts);
        let left = self.waiting.len();
        self.recent = if self.outputs == 0 {
            left
        } else {
            self.recent.min(left)
        };
        self.outputs += 1;
        if self.outputs == Self::WINDOW {
            // Units that produced no frame leave their timestamps behind, which
            // would delay every later frame.
            let fewest = self.fewest.map_or(self.recent, |f| f.min(self.recent));
            for _ in fewest..self.recent {
                self.waiting.pop();
            }
            self.fewest = Some(fewest);
            self.outputs = 0;
        }
        pts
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
    previous: Option<i64>,
    errors: u64,
}

impl H264 {
    fn new(threads: usize) -> Self {
        Self {
            decoder: ThreadedDecoder::new(threads),
            timestamps: Timestamps::default(),
            start: Start::default(),
            interlaced: false,
            previous: None,
            errors: 0,
        }
    }

    fn emit(&mut self, frames: Vec<rust_h264::decoder::Frame>, out: &mut Vec<Frame>) {
        for f in frames {
            let pts = self.timestamps.pop();
            if self.start.shows(pts) {
                out.push(Frame {
                    width: f.width,
                    height: f.height,
                    planes: [f.y, f.u, f.v],
                    bit_depth: f.bit_depth,
                    interlaced: self.interlaced,
                    pts,
                });
            }
        }
    }
}

/// The second field of a frame can arrive as its own unit, half a frame later.
/// The shortest whole frame of interlaced video is 3003 ticks.
fn is_second_field(interlaced: bool, previous: Option<i64>, pts: i64) -> bool {
    interlaced && previous.is_some_and(|p| (1..=2000).contains(&(pts - p)))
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
            }
        }
        if let Some(pts) = pts {
            if !is_second_field(self.interlaced, self.previous, pts) {
                self.timestamps.push(pts);
            }
            self.previous = Some(pts);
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
        let pts = self.timestamps.pop();
        if f.chroma_format_idc == 1 && self.start.shows(pts) {
            out.push(Frame {
                width: f.width,
                height: f.height,
                planes: [f.y, f.u, f.v].map(plane_bytes),
                bit_depth: f.bit_depth,
                interlaced: false,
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

/// Whether an Annex B unit holds a picture decoding can begin at.
fn hevc_has_key_picture(data: &[u8]) -> bool {
    data.windows(4)
        .any(|w| w[..3] == [0, 0, 1] && (16..=21).contains(&(w[3] >> 1 & 0x3f)))
}

impl VideoDecoder for Hevc {
    fn decode(&mut self, data: &[u8], pts: Option<i64>, out: &mut Vec<Frame>) {
        if !self.start.accept(hevc_has_key_picture(data), pts) {
            return;
        }
        if let Some(pts) = pts {
            self.timestamps.push(pts);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_take_timestamps_in_display_order() {
        let mut t = Timestamps::default();
        for pts in [0, 300, 100, 200] {
            t.push(pts);
        }
        assert_eq!([t.pop(), t.pop(), t.pop()], [Some(0), Some(100), Some(200)]);
    }

    #[test]
    fn recovers_from_a_unit_that_gave_no_frame() {
        let mut t = Timestamps::default();
        // Steady decoding, four frames behind the input.
        (0..4).for_each(|n| t.push(n));
        let mut lag = 0;
        for n in 4..1500 {
            t.push(n);
            if n == 600 {
                continue; // This one is lost.
            }
            lag = n - t.pop().unwrap();
        }
        assert_eq!(lag, 4);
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
        assert!(is_second_field(true, Some(3600), 5400));
        assert!(!is_second_field(true, Some(3600), 7200));
        assert!(!is_second_field(true, Some(7200), 3600));
        // 720p50 frames are as close together as fields.
        assert!(!is_second_field(false, Some(3600), 5400));
    }

    #[test]
    fn finds_hevc_key_pictures() {
        assert!(hevc_has_key_picture(&[0, 0, 0, 1, 19 << 1, 1, 0]));
        assert!(!hevc_has_key_picture(&[0, 0, 0, 1, 1 << 1, 1, 0]));
    }
}
