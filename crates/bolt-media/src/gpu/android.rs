//! Video decoding through Android's MediaCodec.

use std::collections::VecDeque;
use std::mem::MaybeUninit;
use std::time::{Duration, Instant};

use ndk::media::media_codec::{
    DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
};
use ndk::media::media_format::MediaFormat;

use super::{Card, GivenUp, Picture, Trouble};
use crate::ts::Codec;
use crate::video::Samples;

pub(super) fn open(codec: Codec, size: (u32, u32)) -> Option<Box<dyn Card>> {
    let kind = match codec {
        Codec::H264 => "video/avc",
        Codec::Hevc => "video/hevc",
        Codec::Mpeg2Video => "video/mpeg2",
        _ => return None,
    };
    let device = Device::open(kind, size)?;
    Some(Box::new(Decoder {
        kind,
        size,
        device,
        layout: None,
        trouble: Trouble::default(),
        times: Times::default(),
        errors: 0,
    }))
}

struct Device(MediaCodec);

// SAFETY: Android allows using a MediaCodec from any thread.
unsafe impl Send for Device {}

impl Device {
    /// Any arrangement of 4:2:0 samples. The decoder then says which it chose.
    const FLEXIBLE: i32 = 0x7f42_0888;

    fn open(kind: &str, (width, height): (u32, u32)) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let codec = MediaCodec::from_decoder_type(kind)?;
        let mut format = MediaFormat::new();
        format.set_str("mime", kind);
        format.set_i32("width", width.cast_signed());
        format.set_i32("height", height.cast_signed());
        format.set_i32("color-format", Self::FLEXIBLE);
        // Room for the largest key pictures.
        let room = (width * height / 4 * 3).max(1 << 20);
        format.set_i32("max-input-size", room.cast_signed());
        let started = codec
            .configure(&format, None, MediaCodecDirection::Decoder)
            .and_then(|()| codec.start());
        match started {
            Ok(()) => Some(Self(codec)),
            Err(e) => {
                eprintln!("could not start the {kind} decoder: {e}");
                None
            }
        }
    }
}

struct Decoder {
    kind: &'static str,
    size: (u32, u32),
    device: Device,
    /// How samples are arranged, once the decoder has said so.
    layout: Option<Layout>,
    trouble: Trouble,
    times: Times,
    errors: u64,
}

impl Decoder {
    /// How long the decoder may take to accept more data.
    const PATIENCE: Duration = Duration::from_secs(1);
    /// How long to wait for the last pictures of a stream.
    const LAST: Duration = Duration::from_millis(500);
    const STEP: Duration = Duration::from_millis(5);
    const END: u32 = 4;

    /// Hands over data, or announces the end if there is none.
    fn put(&mut self, data: Option<(&[u8], u64)>, out: &mut Vec<Picture>) -> Result<(), GivenUp> {
        let started = Instant::now();
        loop {
            let mut buffer = match self.device.0.dequeue_input_buffer(Self::STEP) {
                Ok(DequeuedInputBufferResult::Buffer(buffer)) => buffer,
                Ok(DequeuedInputBufferResult::TryAgainLater) => {
                    // It may be waiting for its pictures to be collected.
                    self.take_all(out)?;
                    if started.elapsed() > Self::PATIENCE {
                        return Err(self.give_up("it accepts no more data"));
                    }
                    continue;
                }
                Err(e) => return Err(self.give_up(e)),
            };
            let end = if data.is_none() { Self::END } else { 0 };
            let (data, time) = data.unwrap_or_default();
            let room = buffer.buffer_mut();
            let length = if data.len() <= room.len() {
                for (to, from) in room.iter_mut().zip(data) {
                    *to = MaybeUninit::new(*from);
                }
                data.len()
            } else {
                self.errors += 1;
                0
            };
            let device = &self.device.0;
            let queued = device.queue_input_buffer(buffer, 0, length, time, end);
            return queued.map_err(|e| self.give_up(e));
        }
    }

    fn take_all(&mut self, out: &mut Vec<Picture>) -> Result<(), GivenUp> {
        while self.take(Duration::ZERO, out)? == Taken::Something {}
        Ok(())
    }

    fn take(&mut self, wait: Duration, out: &mut Vec<Picture>) -> Result<Taken, GivenUp> {
        let buffer = match self.device.0.dequeue_output_buffer(wait) {
            Ok(DequeuedOutputBufferInfoResult::Buffer(buffer)) => buffer,
            Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => return Ok(Taken::Nothing),
            Ok(DequeuedOutputBufferInfoResult::OutputBuffersChanged) => {
                return Ok(Taken::Something);
            }
            Ok(DequeuedOutputBufferInfoResult::OutputFormatChanged) => {
                self.layout = None;
                return Ok(Taken::Something);
            }
            Err(e) => return Err(self.give_up(e)),
        };
        let info = *buffer.info();
        let (from, length) = (info.offset().max(0) as usize, info.size().max(0) as usize);
        let mut copied = Ok(());
        if length > 0 {
            let layout = *self.layout.get_or_insert_with(|| {
                let format = self.device.0.output_format();
                println!("{} pictures: {format}", self.kind);
                Layout::read(&format, self.size)
            });
            let data = buffer.buffer().get(from..).unwrap_or_default();
            match layout.planes(data, self.size) {
                Some((planes, bit_depth)) => {
                    out.push(Picture {
                        width: self.size.0,
                        height: self.size.1,
                        planes,
                        bit_depth,
                        pts: self.times.back(info.presentation_time_us()),
                    });
                    self.trouble.showed();
                }
                None => copied = Err(format!("cannot read its pictures: {layout:?}")),
            }
        }
        let released = self.device.0.release_output_buffer(buffer, false);
        copied.map_err(|e| self.give_up(e))?;
        released.map_err(|e| self.give_up(e))?;
        Ok(if info.flags() & Self::END != 0 {
            Taken::End
        } else {
            Taken::Something
        })
    }

    fn give_up(&mut self, reason: impl std::fmt::Display) -> GivenUp {
        self.errors += 1;
        eprintln!("giving up on the {} decoder: {reason}", self.kind);
        GivenUp
    }
}

impl Card for Decoder {
    fn decode(
        &mut self,
        data: &[u8],
        pts: Option<i64>,
        size: (u32, u32),
        out: &mut Vec<Picture>,
    ) -> Result<(), GivenUp> {
        if size != self.size {
            self.finish(out);
            self.device = Device::open(self.kind, size).ok_or(GivenUp)?;
            (self.size, self.layout) = (size, None);
        }
        self.trouble.unit()?;
        let time = self.times.stamp(pts);
        self.put(Some((data, time)), out)?;
        self.take_all(out)
    }

    fn finish(&mut self, out: &mut Vec<Picture>) {
        if self.put(None, out).is_err() {
            return;
        }
        let started = Instant::now();
        while started.elapsed() < Self::LAST {
            match self.take(Self::STEP, out) {
                Ok(Taken::Something | Taken::Nothing) => {}
                Ok(Taken::End) | Err(GivenUp) => return,
            }
        }
    }

    fn errors(&self) -> u64 {
        self.errors
    }
}

#[derive(PartialEq, Eq)]
enum Taken {
    Something,
    Nothing,
    End,
}

/// Turns timestamps into the microseconds that MediaCodec wants, and back.
#[derive(Default)]
struct Times {
    last: u64,
    /// Made up for units without a timestamp.
    made_up: VecDeque<u64>,
}

impl Times {
    fn stamp(&mut self, pts: Option<i64>) -> u64 {
        self.last = if let Some(pts) = pts.and_then(|pts| u64::try_from(pts).ok()) {
            pts * 100 / 9
        } else {
            if self.made_up.len() >= 64 {
                self.made_up.pop_front();
            }
            self.made_up.push_back(self.last + 1);
            self.last + 1
        };
        self.last
    }

    fn back(&mut self, time: i64) -> Option<i64> {
        let made_up = self.made_up.iter().position(|t| t.cast_signed() == time);
        if let Some(at) = made_up {
            self.made_up.remove(at);
            return None;
        }
        Some((time * 9 + 50) / 100)
    }
}

#[derive(Clone, Copy, Debug)]
struct Layout {
    arrangement: i32,
    /// Bytes from one line to the next.
    stride: usize,
    /// Lines from one plane to the next.
    lines: usize,
}

impl Layout {
    const PLANAR: i32 = 19;
    const SEMI_PLANAR: i32 = 21;
    /// Like `SEMI_PLANAR`, with ten bits at the top of each word.
    const P010: i32 = 54;

    fn read(format: &MediaFormat, (width, height): (u32, u32)) -> Self {
        let number = |name, least: u32| {
            let given = format.i32(name).unwrap_or(0).max(0) as usize;
            given.max(least as usize)
        };
        let arrangement = format.i32("color-format").unwrap_or(0);
        let bytes = if arrangement == Self::P010 { 2 } else { 1 };
        Self {
            arrangement,
            stride: number("stride", width * bytes),
            lines: number("slice-height", height),
        }
    }

    /// Copies a picture, leaving out what lies beyond its edges.
    fn planes(&self, data: &[u8], (width, height): (u32, u32)) -> Option<([Samples; 3], u8)> {
        let (width, height) = (width as usize, height as usize);
        let (across, down) = (width.div_ceil(2), height.div_ceil(2));
        let colours = data.get(self.stride * self.lines..)?;
        match self.arrangement {
            Self::PLANAR => {
                let stride = self.stride.div_ceil(2);
                let second = colours.get(stride * self.lines.div_ceil(2)..)?;
                let planes = [
                    lines(data, self.stride, width, height)?,
                    lines(colours, stride, across, down)?,
                    lines(second, stride, across, down)?,
                ];
                Some((planes.map(Samples::Bytes), 8))
            }
            Self::SEMI_PLANAR | Device::FLEXIBLE => {
                let y = lines(data, self.stride, width, height)?;
                let mut u = Vec::with_capacity(across * down);
                let mut v = Vec::with_capacity(across * down);
                for n in 0..down {
                    let line = colours.get(n * self.stride..)?.get(..across * 2)?;
                    let pairs = line.as_chunks().0;
                    u.extend(pairs.iter().map(|[u, _]| *u));
                    v.extend(pairs.iter().map(|[_, v]| *v));
                }
                Some(([y, u, v].map(Samples::Bytes), 8))
            }
            Self::P010 => {
                let word = |low: u8, high: u8| u16::from_le_bytes([low, high]) >> 6;
                let mut y = Vec::with_capacity(width * height);
                for n in 0..height {
                    let line = data.get(n * self.stride..)?.get(..width * 2)?;
                    y.extend(line.as_chunks().0.iter().map(|[l, h]| word(*l, *h)));
                }
                let mut u = Vec::with_capacity(across * down);
                let mut v = Vec::with_capacity(across * down);
                for n in 0..down {
                    let line = colours.get(n * self.stride..)?.get(..across * 4)?;
                    let pairs = line.as_chunks().0;
                    u.extend(pairs.iter().map(|[l, h, _, _]| word(*l, *h)));
                    v.extend(pairs.iter().map(|[_, _, l, h]| word(*l, *h)));
                }
                Some(([y, u, v].map(Samples::Words), 10))
            }
            _ => None,
        }
    }
}

fn lines(data: &[u8], stride: usize, width: usize, height: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(width * height);
    for n in 0..height {
        out.extend_from_slice(data.get(n * stride..)?.get(..width)?);
    }
    Some(out)
}
