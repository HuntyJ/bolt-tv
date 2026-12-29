//! Video decoding through Android's MediaCodec. Where the interface has given
//! it a screen, it shows the pictures itself: many televisions and sticks are
//! too slow to have every picture copied.

use std::collections::VecDeque;
use std::mem::MaybeUninit;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ndk::media::media_codec::{
    DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
    OutputBuffer,
};
use ndk::media::media_format::MediaFormat;
use ndk::native_window::NativeWindow;

use super::{Card, GivenUp, Kept, Picture, Show, Trouble};
use crate::ts::Codec;
use crate::video::Samples;

/// Where decoders can show pictures by themselves.
#[derive(Clone)]
pub enum Screen {
    None,
    /// There will be one shortly.
    Coming,
    Here(NativeWindow),
}

static SCREEN: Mutex<Screen> = Mutex::new(Screen::None);
static SCREEN_CHANGED: Condvar = Condvar::new();

/// Applies to channels opened from now on.
pub fn set_screen(screen: Screen) {
    *SCREEN.lock().unwrap_or_else(PoisonError::into_inner) = screen;
    SCREEN_CHANGED.notify_all();
}

type Job = Box<dyn FnOnce() + Send>;

static ON_PICTURE: Mutex<Option<Job>> = Mutex::new(None);

/// Runs this once, when a decoder shows its next picture by itself.
pub fn on_picture(job: impl FnOnce() + Send + 'static) {
    *ON_PICTURE.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(job));
}

fn screen() -> Option<NativeWindow> {
    const PATIENCE: Duration = Duration::from_secs(2);
    let guard = SCREEN.lock().unwrap_or_else(PoisonError::into_inner);
    let coming = |screen: &mut Screen| matches!(screen, Screen::Coming);
    let (guard, _) = SCREEN_CHANGED
        .wait_timeout_while(guard, PATIENCE, coming)
        .unwrap_or_else(PoisonError::into_inner);
    match &*guard {
        Screen::Here(window) => Some(window.clone()),
        Screen::None | Screen::Coming => None,
    }
}

pub(super) fn open(codec: Codec, size: (u32, u32), whole: bool) -> Option<Box<dyn Card>> {
    let kind = match codec {
        Codec::H264 => "video/avc",
        Codec::Hevc => "video/hevc",
        Codec::Mpeg2Video => "video/mpeg2",
        _ => return None,
    };
    let screen = if whole { screen() } else { None };
    if let Some(screen) = screen
        && let Some(device) = Device::open(kind, size, Some(&screen))
    {
        return Some(Box::new(Direct {
            kind,
            size,
            screen,
            device: Arc::new(device),
            waiting: VecDeque::new(),
            trouble: Trouble::default(),
            times: Times::default(),
            errors: 0,
        }));
    }
    let device = Device::open(kind, size, None)?;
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

// SAFETY: Android allows using a MediaCodec from any thread, and from several at
// once.
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

impl Device {
    /// Any arrangement of 4:2:0 samples. The decoder then says which it chose.
    const FLEXIBLE: i32 = 0x7f42_0888;

    fn open(
        kind: &str,
        (width, height): (u32, u32),
        screen: Option<&NativeWindow>,
    ) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let codec = MediaCodec::from_decoder_type(kind)?;
        let mut format = MediaFormat::new();
        format.set_str("mime", kind);
        format.set_i32("width", width.cast_signed());
        format.set_i32("height", height.cast_signed());
        if screen.is_none() {
            format.set_i32("color-format", Self::FLEXIBLE);
        }
        // Room for the largest key pictures.
        let room = (width * height / 4 * 3).max(1 << 20);
        format.set_i32("max-input-size", room.cast_signed());
        let started = codec
            .configure(&format, screen, MediaCodecDirection::Decoder)
            .and_then(|()| codec.start());
        match started {
            Ok(()) => Some(Self(codec)),
            Err(e) => {
                eprintln!("could not start the {kind} decoder: {e}");
                None
            }
        }
    }

    /// Hands over data, or announces the end if there is none. Returns `false`
    /// if the decoder takes nothing at the moment.
    fn put(&self, data: Option<(&[u8], u64)>, wait: Duration) -> Result<bool, String> {
        let mut buffer = match self.0.dequeue_input_buffer(wait) {
            Ok(DequeuedInputBufferResult::Buffer(buffer)) => buffer,
            Ok(DequeuedInputBufferResult::TryAgainLater) => return Ok(false),
            Err(e) => return Err(e.to_string()),
        };
        let end = if data.is_none() { Self::END } else { 0 };
        let (data, time) = data.unwrap_or_default();
        let room = buffer.buffer_mut();
        // A picture that does not fit is left out.
        let length = if data.len() <= room.len() {
            data.len()
        } else {
            0
        };
        for (to, from) in room.iter_mut().zip(&data[..length]) {
            *to = MaybeUninit::new(*from);
        }
        self.0
            .queue_input_buffer(buffer, 0, length, time, end)
            .map_err(|e| e.to_string())?;
        Ok(true)
    }

    const END: u32 = 4;
}

/// Decodes straight to the screen.
struct Direct {
    kind: &'static str,
    size: (u32, u32),
    screen: NativeWindow,
    device: Arc<Device>,
    /// Data with its time. The decoder takes more only while it has room for
    /// more pictures, and those are only freed when they are due.
    waiting: VecDeque<(Vec<u8>, u64)>,
    trouble: Trouble,
    times: Times,
    errors: u64,
}

impl Direct {
    fn feed(&mut self) -> Result<(), String> {
        while let Some((data, time)) = self.waiting.front() {
            if !self.device.put(Some((data, *time)), Duration::ZERO)? {
                break;
            }
            self.waiting.pop_front();
        }
        Ok(())
    }

    fn take(&mut self, out: &mut Vec<Picture>) -> Result<(), String> {
        loop {
            match self.device.0.dequeue_output_buffer(Duration::ZERO) {
                Ok(DequeuedOutputBufferInfoResult::Buffer(buffer)) => {
                    let time = buffer.info().presentation_time_us();
                    // SAFETY: only the lifetime changes. The buffer borrows the
                    // decoder, which `KeptBuffer` keeps in place for longer.
                    let buffer = unsafe {
                        std::mem::transmute::<OutputBuffer<'_>, OutputBuffer<'static>>(buffer)
                    };
                    out.push(Picture {
                        width: self.size.0,
                        height: self.size.1,
                        planes: [const { Samples::Bytes(Vec::new()) }; 3],
                        bit_depth: 8,
                        pts: self.times.back(time),
                        kept: Some(Kept(Arc::new(KeptBuffer {
                            buffer: Mutex::new(Some(buffer)),
                            device: self.device.clone(),
                        }))),
                    });
                    self.trouble.showed();
                }
                Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => return Ok(()),
                Ok(_) => {}
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    /// The screen only takes another decoder once this one has let go of it.
    fn stop(&mut self) {
        self.waiting.clear();
        if let Err(e) = self.device.0.stop() {
            eprintln!("could not stop the {} decoder: {e}", self.kind);
        }
    }

    fn give_up(&mut self, reason: &str) -> GivenUp {
        self.errors += 1;
        eprintln!("giving up on the {} decoder: {reason}", self.kind);
        GivenUp
    }
}

impl Card for Direct {
    fn decode(
        &mut self,
        data: &[u8],
        pts: Option<i64>,
        size: (u32, u32),
        out: &mut Vec<Picture>,
    ) -> Result<(), GivenUp> {
        if size != self.size {
            self.stop();
            let device = Device::open(self.kind, size, Some(&self.screen)).ok_or(GivenUp)?;
            (self.device, self.size) = (Arc::new(device), size);
        }
        // While pictures wait to be shown, there may be no room for others.
        if Arc::strong_count(&self.device) == 1 {
            self.trouble.unit()?;
        }
        let time = self.times.stamp(pts);
        self.waiting.push_back((data.to_vec(), time));
        self.collect(out)
    }

    fn collect(&mut self, out: &mut Vec<Picture>) -> Result<(), GivenUp> {
        self.feed()
            .and_then(|()| self.take(out))
            .map_err(|e| self.give_up(&e))
    }

    fn finish(&mut self, _out: &mut Vec<Picture>) {
        // Pictures cannot outlast the decoder.
        self.stop();
    }

    fn errors(&self) -> u64 {
        self.errors
    }
}

impl Drop for Direct {
    fn drop(&mut self) {
        self.stop();
    }
}

struct KeptBuffer {
    buffer: Mutex<Option<OutputBuffer<'static>>>,
    /// What `buffer` borrows from.
    device: Arc<Device>,
}

// SAFETY: as for `Device`. The buffer is only a number and a reference to it.
unsafe impl Send for KeptBuffer {}
unsafe impl Sync for KeptBuffer {}

impl KeptBuffer {
    fn take(&self) -> Option<OutputBuffer<'static>> {
        self.buffer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

impl Show for KeptBuffer {
    fn show(&self, at: Instant) {
        if let Some(buffer) = self.take() {
            // Fails only if the decoder has stopped, which takes the picture
            // with it.
            let shown = self
                .device
                .0
                .release_output_buffer_at_time(buffer, nanoseconds(at));
            if shown.is_ok() {
                let job = ON_PICTURE
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                if let Some(job) = job {
                    job();
                }
            }
        }
    }
}

impl Drop for KeptBuffer {
    fn drop(&mut self) {
        if let Some(buffer) = self.take() {
            // As in `show`.
            let _ = self.device.0.release_output_buffer(buffer, false);
        }
    }
}

/// A moment on the clock that Android times the screen with.
fn nanoseconds(at: Instant) -> i64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is valid for writing. This clock always exists.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut time) };
    let now = Instant::now();
    let nanoseconds = |d: Duration| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX);
    #[allow(clippy::useless_conversion, reason = "smaller on some processors")]
    let clock = i64::from(time.tv_sec) * 1_000_000_000 + i64::from(time.tv_nsec);
    clock + nanoseconds(at.saturating_duration_since(now))
        - nanoseconds(now.saturating_duration_since(at))
}

/// Decodes to ordinary memory.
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

    /// Hands over data, or announces the end if there is none.
    fn put(&mut self, data: Option<(&[u8], u64)>, out: &mut Vec<Picture>) -> Result<(), GivenUp> {
        let started = Instant::now();
        while !self
            .device
            .put(data, Self::STEP)
            .map_err(|e| self.give_up(e))?
        {
            // It may be waiting for its pictures to be collected.
            self.take_all(out)?;
            if started.elapsed() > Self::PATIENCE {
                return Err(self.give_up("it accepts no more data"));
            }
        }
        Ok(())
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
                        kept: None,
                    });
                    self.trouble.showed();
                }
                None => copied = Err(format!("cannot read its pictures: {layout:?}")),
            }
        }
        let released = self.device.0.release_output_buffer(buffer, false);
        copied.map_err(|e| self.give_up(e))?;
        released.map_err(|e| self.give_up(e))?;
        Ok(if info.flags() & Device::END != 0 {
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
            self.device = Device::open(self.kind, size, None).ok_or(GivenUp)?;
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
