//! Sound output, which also provides the clock that video follows.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, ErrorKind, SampleFormat, StreamConfig};

use crate::audio::Pcm;

const TICKS: i64 = 90_000;
/// Sound held back before playing, to ride out uneven delivery.
const BUFFER: i64 = TICKS * 6 / 10;
const MAX_BUFFER: i64 = TICKS * 2;
/// A bigger backlog than this means the stream arrived faster than real time.
const MAX_QUEUED: i64 = TICKS * 10;
/// Timestamps are rounded; smaller differences than this are not gaps.
const TOLERANCE: i64 = TICKS / 100;
const MAX_GAP: i64 = TICKS;
/// How long to wait before trying a sound device again.
const RETRY: Duration = Duration::from_secs(1);

/// Queue between the decoder and the sound card.
pub struct AudioQueue {
    state: Mutex<State>,
}

struct State {
    rate: u32,
    samples: VecDeque<[f32; 2]>,
    /// Timestamp of the first queued sample.
    head: Option<i64>,
    /// Fraction of a tick left over from advancing `head`.
    remainder: i64,
    playing: bool,
    /// There is no sound device at present.
    lost: bool,
    buffer: i64,
    /// Timestamp being heard at an instant, updated by each callback.
    heard: Option<(i64, Instant)>,
    volume: f32,
    resample: Resampler,
}

#[derive(Default)]
struct Resampler {
    from: u32,
    /// Position between `last` and the next input sample.
    position: f64,
    last: [f32; 2],
}

impl Resampler {
    fn push(&mut self, pcm: &Pcm, to: u32, out: &mut VecDeque<[f32; 2]>) {
        let input = pcm.samples.as_chunks::<2>().0.iter().copied();
        if pcm.rate == to {
            out.extend(input);
            return;
        }
        if self.from != pcm.rate {
            *self = Self {
                from: pcm.rate,
                ..Self::default()
            };
        }
        let step = f64::from(pcm.rate) / f64::from(to);
        for sample in input {
            while self.position < 1.0 {
                let t = self.position as f32;
                out.push_back([0, 1].map(|c| self.last[c] + (sample[c] - self.last[c]) * t));
                self.position += step;
            }
            self.position -= 1.0;
            self.last = sample;
        }
    }
}

impl State {
    fn queued(&self) -> i64 {
        self.samples.len() as i64 * TICKS / i64::from(self.rate)
    }

    fn reset(&mut self) {
        self.samples.clear();
        self.head = None;
        self.remainder = 0;
        self.playing = false;
        self.heard = None;
    }

    fn skip(&mut self, count: usize) {
        let count = count.min(self.samples.len());
        self.samples.drain(..count);
        self.advance(count);
    }

    fn advance(&mut self, count: usize) {
        let ticks = count as i64 * TICKS + self.remainder;
        self.remainder = ticks % i64::from(self.rate);
        if let Some(head) = &mut self.head {
            *head += ticks / i64::from(self.rate);
        }
    }
}

impl AudioQueue {
    fn new(rate: u32) -> Self {
        Self {
            state: Mutex::new(State {
                rate,
                samples: VecDeque::new(),
                head: None,
                remainder: 0,
                playing: false,
                lost: false,
                buffer: BUFFER,
                heard: None,
                volume: 1.0,
                resample: Resampler::default(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic elsewhere leaves nothing here that is unsafe to keep using.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn push(&self, pcm: &Pcm) {
        let mut guard = self.lock();
        let s = &mut *guard;
        if s.lost {
            return;
        }
        if let (Some(head), Some(pts)) = (s.head, pcm.pts) {
            let gap = pts - (head + s.queued());
            if gap.abs() > MAX_GAP {
                s.reset();
            } else if gap > TOLERANCE {
                let silent = gap * i64::from(s.rate) / TICKS;
                s.samples
                    .extend(std::iter::repeat_n([0.0; 2], silent as usize));
            } else if gap < -TOLERANCE {
                return; // Already queued.
            }
        }
        if s.head.is_none() {
            s.head = pcm.pts;
            if s.head.is_none() {
                return; // Without a time it cannot be matched to the picture.
            }
        }
        s.resample.push(pcm, s.rate, &mut s.samples);
        if s.queued() > MAX_QUEUED {
            let excess = s.queued() - s.buffer;
            s.skip((excess * i64::from(s.rate) / TICKS) as usize);
        }
        if !s.playing && s.queued() >= s.buffer {
            s.playing = true;
        }
    }

    /// Empties the queue, for a new channel or sound track.
    pub fn clear(&self) {
        let mut s = self.lock();
        s.reset();
        s.buffer = BUFFER;
    }

    /// Drops everything until there is a sound device again.
    fn lose_device(&self) {
        let mut s = self.lock();
        s.reset();
        s.lost = true;
    }

    /// Starts again on a device with this sample rate.
    fn use_device(&self, rate: u32) {
        let mut s = self.lock();
        s.reset();
        s.rate = rate;
        s.resample = Resampler::default();
        s.lost = false;
    }

    /// Whether there is no sound device, so that the picture has to keep time.
    pub fn is_lost(&self) -> bool {
        self.lock().lost
    }

    /// Pauses sound until `extra` more is buffered, because the picture is
    /// arriving later than the sound.
    pub fn hold(&self, extra: i64) {
        let mut s = self.lock();
        if s.playing && s.buffer < MAX_BUFFER {
            s.buffer = (s.queued() + extra).clamp(s.buffer, MAX_BUFFER);
            s.playing = s.queued() >= s.buffer;
            if !s.playing {
                s.heard = None;
            }
        }
    }

    pub fn set_volume(&self, volume: f32) {
        self.lock().volume = volume.clamp(0.0, 1.0);
    }

    /// Timestamp being heard at `now`, or `None` while nothing plays.
    pub fn clock(&self, now: Instant) -> Option<i64> {
        let s = self.lock();
        let (pts, at) = s.heard?;
        Some(pts + ticks_between(at, now))
    }

    fn fill<T: cpal::Sample + cpal::FromSample<f32>>(
        &self,
        out: &mut [T],
        channels: usize,
        now: Instant,
        latency: Duration,
    ) {
        let mut guard = self.lock();
        let s = &mut *guard;
        out.fill(T::from_sample(0.0));
        if !s.playing {
            return;
        }
        let frames = out.len() / channels;
        let count = frames.min(s.samples.len());
        for (frame, sample) in out.chunks_exact_mut(channels).zip(s.samples.drain(..count)) {
            if channels == 1 {
                frame[0] = T::from_sample((sample[0] + sample[1]) * 0.5 * s.volume);
            } else {
                frame[0] = T::from_sample(sample[0] * s.volume);
                frame[1] = T::from_sample(sample[1] * s.volume);
            }
        }
        s.heard = s.head.map(|pts| (pts, now + latency));
        s.advance(count);
        if count < frames {
            // Ran dry. Wait for a larger reserve before continuing.
            s.playing = false;
            s.heard = None;
            s.buffer = (s.buffer * 5 / 4).min(MAX_BUFFER);
        }
    }
}

fn ticks_between(from: Instant, to: Instant) -> i64 {
    let ticks = |d: Duration| (d.as_micros() as i64) * TICKS / 1_000_000;
    if to >= from {
        ticks(to - from)
    } else {
        -ticks(from - to)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OutputError {
    #[error("no sound device found")]
    NoDevice,
    #[error("the sound device could not be used: {0}")]
    Device(#[from] cpal::Error),
    #[error("the sound device uses an unsupported format: {0}")]
    Format(SampleFormat),
}

/// Plays the sound of a queue until this is dropped. When the sound device goes
/// away, for example with its cable, the next one takes over.
pub struct AudioOutput {
    queue: Arc<AudioQueue>,
    events: Sender<Event>,
    keeper: Option<JoinHandle<()>>,
}

enum Event {
    /// The device with this number does not work any more.
    Lost(u32),
    /// Whether sound is needed at the moment.
    Needed(bool),
    Stop,
}

impl AudioOutput {
    pub fn open() -> Result<Self, OutputError> {
        let queue = Arc::new(AudioQueue::new(48_000));
        let (events, received) = mpsc::channel();
        let (opened, result) = mpsc::channel();
        let keeper = {
            let (queue, events) = (queue.clone(), events.clone());
            std::thread::Builder::new()
                .name("sound".into())
                .spawn(move || match open_stream(&queue, &events, 0) {
                    Ok(stream) => {
                        // Nobody waits only if this is being dropped already.
                        let _ = opened.send(Ok(()));
                        keep_open(&queue, stream, &events, &received);
                    }
                    Err(e) => drop(opened.send(Err(e))),
                })
                .ok()
        };
        result.recv().unwrap_or(Err(OutputError::NoDevice))?;
        Ok(Self {
            queue,
            events,
            keeper,
        })
    }

    pub fn queue(&self) -> Arc<AudioQueue> {
        self.queue.clone()
    }

    /// Lets go of the sound device while nothing needs it. Left open it would
    /// go on playing silence.
    pub fn set_needed(&self, needed: bool) {
        // Fails only if the thread has ended.
        let _ = self.events.send(Event::Needed(needed));
    }
}

impl Drop for AudioOutput {
    fn drop(&mut self) {
        // Fails only if the thread has ended.
        let _ = self.events.send(Event::Stop);
        if let Some(keeper) = self.keeper.take() {
            let _ = keeper.join();
        }
    }
}

/// A stream that is stopped before it is closed.
struct Playing(cpal::Stream);

impl Drop for Playing {
    fn drop(&mut self) {
        // Fails if the device is gone, which stops the sound as well.
        let _ = self.0.pause();
        if cfg!(target_os = "android") {
            // Up to Android 9, the system may still be asking for sound, and
            // crashes if the stream disappears meanwhile.
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Replaces the stream whenever its device is lost.
fn keep_open(
    queue: &Arc<AudioQueue>,
    stream: cpal::Stream,
    events: &Sender<Event>,
    received: &Receiver<Event>,
) {
    let mut number = 0;
    let mut stream = Some(Playing(stream));
    let mut needed = true;
    loop {
        let event = if stream.is_some() || !needed {
            received.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            received.recv_timeout(RETRY)
        };
        match event {
            Ok(Event::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            // From a stream that has been replaced already.
            Ok(Event::Lost(lost)) if lost != number => continue,
            Ok(Event::Needed(now)) if now == needed => continue,
            Ok(Event::Needed(now)) => needed = now,
            Ok(Event::Lost(_)) | Err(RecvTimeoutError::Timeout) => {}
        }
        queue.lose_device();
        // The old one may have to be gone for the device to be free.
        drop(stream.take());
        number += 1;
        if needed {
            stream = open_stream(queue, events, number).ok().map(Playing);
        }
    }
}

fn open_stream(
    queue: &Arc<AudioQueue>,
    events: &Sender<Event>,
    number: u32,
) -> Result<cpal::Stream, OutputError> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or(OutputError::NoDevice)?;
    // Broadcast sound is 48 kHz; asking for that avoids resampling.
    let preferred = device.supported_output_configs().ok().and_then(|configs| {
        configs
            .filter(|c| c.channels() == 2 && c.sample_format() == SampleFormat::F32)
            .find_map(|c| c.try_with_sample_rate(48_000))
    });
    let supported = match preferred {
        Some(config) => config,
        None => device.default_output_config()?,
    };
    let mut config: StreamConfig = supported.config();
    if cfg!(target_os = "android") {
        // A twentieth of a second at a time. Android's own choice is too short
        // for the processors of some televisions, and the sound drops out.
        config.buffer_size = BufferSize::Fixed(config.sample_rate / 20);
    }
    let lost = {
        let events = events.clone();
        // Fails only while the sound is being stopped.
        move || drop(events.send(Event::Lost(number)))
    };
    let stream = match supported.sample_format() {
        SampleFormat::F32 => stream::<f32>(&device, config, queue.clone(), lost),
        SampleFormat::I16 => stream::<i16>(&device, config, queue.clone(), lost),
        SampleFormat::I32 => stream::<i32>(&device, config, queue.clone(), lost),
        SampleFormat::U16 => stream::<u16>(&device, config, queue.clone(), lost),
        format => return Err(OutputError::Format(format)),
    }?;
    stream.play()?;
    queue.use_device(config.sample_rate);
    Ok(stream)
}

fn stream<T: cpal::SizedSample + cpal::FromSample<f32>>(
    device: &cpal::Device,
    config: StreamConfig,
    queue: Arc<AudioQueue>,
    lost: impl Fn() + Send + 'static,
) -> Result<cpal::Stream, cpal::Error> {
    let channels = usize::from(config.channels);
    device.build_output_stream(
        config,
        move |out: &mut [T], info: &cpal::OutputCallbackInfo| {
            let time = info.timestamp();
            let latency = time.playback.duration_since(time.callback);
            queue.fill(out, channels, Instant::now(), latency);
        },
        move |error| {
            eprintln!("sound: {error}");
            if matches!(
                error.kind(),
                ErrorKind::DeviceNotAvailable
                    | ErrorKind::HostUnavailable
                    | ErrorKind::StreamInvalidated
                    | ErrorKind::BackendError
            ) {
                lost();
            }
        },
        None,
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    pub fn queue() -> AudioQueue {
        AudioQueue::new(RATE)
    }

    /// Plays `ms` of sound as a device would, and returns the left channel.
    pub fn play(queue: &AudioQueue, ms: usize, now: Instant) -> Vec<f32> {
        let mut out = vec![0.0; ms * 48 * 2];
        queue.fill(&mut out, 2, now, Duration::ZERO);
        out.into_iter().step_by(2).collect()
    }

    fn pcm(ms: usize, pts: i64) -> Pcm {
        Pcm {
            rate: RATE,
            samples: vec![0.5; ms * 48 * 2],
            pts: Some(pts),
        }
    }

    #[test]
    fn waits_for_a_reserve_then_keeps_time() {
        let q = queue();
        let t = Instant::now();
        q.push(&pcm(500, 1000));
        assert_eq!(play(&q, 10, t), vec![0.0; 480]);
        assert_eq!(q.clock(t), None);
        q.push(&pcm(200, 1000 + 45_000));
        assert_eq!(play(&q, 10, t), vec![0.5; 480]);
        assert_eq!(q.clock(t), Some(1000));
        play(&q, 10, t + Duration::from_millis(10));
        assert_eq!(q.clock(t + Duration::from_millis(15)), Some(1000 + 1350));
    }

    #[test]
    fn running_dry_stops_the_clock_and_grows_the_reserve() {
        let q = queue();
        let t = Instant::now();
        q.push(&pcm(600, 0));
        play(&q, 700, t);
        assert_eq!(q.clock(t), None);
        q.push(&pcm(600, 54_000));
        play(&q, 10, t);
        assert_eq!(q.clock(t), None);
        q.push(&pcm(200, 108_000));
        play(&q, 10, t);
        assert_eq!(q.clock(t), Some(54_000));
    }

    #[test]
    fn fills_short_gaps_and_ignores_repeats() {
        let q = queue();
        let t = Instant::now();
        q.push(&pcm(600, 0));
        q.push(&pcm(600, 0)); // repeated
        q.push(&pcm(100, 63_000)); // 100 ms missing
        let heard = play(&q, 800, t);
        assert_eq!(heard[600 * 48 - 1], 0.5);
        assert_eq!(heard[650 * 48], 0.0);
        assert_eq!(heard[750 * 48], 0.5);
    }

    #[test]
    fn starts_again_when_timestamps_jump() {
        let q = queue();
        let t = Instant::now();
        q.push(&pcm(600, 0));
        play(&q, 10, t);
        q.push(&pcm(600, 90_000 * 1000));
        play(&q, 10, t);
        assert_eq!(q.clock(t), Some(90_000 * 1000));
    }

    #[test]
    fn starts_afresh_on_another_device() {
        let q = queue();
        let t = Instant::now();
        q.push(&pcm(600, 0));
        play(&q, 10, t);
        q.lose_device();
        assert!(q.is_lost());
        assert_eq!(q.clock(t), None);
        q.push(&pcm(600, 54_000)); // cannot be heard any more
        q.use_device(RATE);
        assert_eq!(play(&q, 10, t), vec![0.0; 480]);
        q.push(&pcm(600, 270_000));
        assert_eq!(play(&q, 10, t), vec![0.5; 480]);
        assert_eq!(q.clock(t), Some(270_000));
    }

    #[test]
    fn hold_waits_for_more_sound() {
        let q = queue();
        let t = Instant::now();
        q.push(&pcm(600, 0));
        play(&q, 10, t);
        q.hold(TICKS / 10);
        assert_eq!(play(&q, 10, t), vec![0.0; 480]);
        assert_eq!(q.clock(t), None);
        q.push(&pcm(100, 54_000));
        assert_eq!(play(&q, 10, t), vec![0.5; 480]);
    }

    #[test]
    fn resampling_keeps_the_duration() {
        let q = queue();
        for n in 0..10 {
            q.push(&Pcm {
                rate: 32_000,
                samples: vec![0.5; 3200 * 2],
                pts: Some(n * 9000),
            });
        }
        let queued = q.lock().samples.len() as i64;
        assert!((queued - 48_000).abs() < 10, "{queued}");
    }
}
