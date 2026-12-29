//! Live playback: reading, decoding and matching picture to sound.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::audio::AudioDecoder;
use crate::output::AudioQueue;
use crate::subtitle::{self, Content};
use crate::ts::{Codec, Demuxer, Event, Pes, Track};
use crate::video::{self, Frame};

/// Decoded pictures kept ready. A 4K picture takes 25 MB, so pictures wait in
/// compressed form instead.
const READY_FRAMES: usize = 8;
/// Compressed pictures waiting for the decoder: at least ten seconds.
const WAITING_UNITS: usize = 600;
const SECOND: i64 = 90_000;
/// Frames in a row that must be late before sound is held back for them.
const LATE_LIMIT: u32 = 5;
const RETRY_DELAY: Duration = Duration::from_millis(1500);
/// Encrypted packets without a picture before the channel counts as encrypted.
const ENCRYPTED_PACKETS: u64 = 500;
const UNREADABLE_UNITS: u64 = 40;
/// Pictures received without any sound before the picture carries on alone: two
/// to four seconds. Some channels list a sound track but send nothing usable.
const SOUNDLESS_UNITS: u32 = 100;
/// Waiting pictures this late are dropped, so that a hidden window, which draws
/// nothing, does not hold up decoding.
const STALE: i64 = SECOND / 2;
/// How long before its time a decoder gets told to show a picture it keeps. It
/// needs to know at least a refresh of the screen or two in advance.
const NOTICE: i64 = SECOND / 20;
/// How often to look for pictures that a decoder has finished. Only those on
/// Android work on their own.
const COLLECT: Duration = Duration::from_millis(if cfg!(target_os = "android") { 5 } else { 1000 });

pub type StopFn = Box<dyn Fn() + Send>;
/// Opens the stream. It must hand over a way to interrupt it before blocking.
pub type OpenFn =
    Box<dyn Fn(&mut dyn FnMut(StopFn)) -> Result<Box<dyn Read + Send>, String> + Send>;

/// Which sound track to play.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SoundChoice {
    /// The track chosen for this channel, by packet identifier and language.
    pub track: Option<(u16, Option<String>)>,
    /// Languages preferred on every channel, best first.
    pub languages: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Connecting,
    Playing,
    /// Playback cannot continue for this reason; retrying.
    Problem(String),
}

/// A picture to put on screen.
#[derive(Clone)]
pub struct Picture {
    pub frame: Arc<Frame>,
    /// For interlaced video: show the later of the two fields.
    pub second_field: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub shown: u64,
    /// Decoded too late to be shown.
    pub skipped: u64,
    pub decode_errors: u64,
    /// Whether the graphics card decodes the picture.
    pub graphics_card: bool,
}

/// Where the pictures go.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Output {
    /// There are none yet.
    Nothing,
    /// To whoever asks for them with [`Viewer::picture`].
    Viewer,
    /// To the screen, by the decoder itself. The shape is width over height,
    /// when the stream says so.
    Screen(Option<f32>),
}

struct Shared {
    stop: AtomicBool,
    /// The stream has ended, so nobody waits for its last pictures.
    ended: AtomicBool,
    interrupt: Mutex<Option<StopFn>>,
    status: Mutex<Status>,
    tracks: Mutex<Vec<Track>>,
    sound: Mutex<SoundChoice>,
    subtitle: Mutex<subtitle::Choice>,
    subtitles: Mutex<subtitle::Screen>,
    /// Sound track being decoded, or 0 for none.
    audio_playing: AtomicU32,
    frames: Mutex<Frames>,
    room: Condvar,
    errors: AtomicU64,
    graphics_card: AtomicBool,
    /// Pictures received but not yet decoded.
    waiting: AtomicU32,
    /// No sound will come, so the picture has to keep its own time.
    silent: AtomicBool,
}

#[derive(Default)]
struct Frames {
    ready: VecDeque<Arc<Frame>>,
    current: Option<Picture>,
    /// Own clock for channels without sound.
    epoch: Option<(i64, Instant)>,
    /// The time in the broadcast when a picture was last asked for.
    clock: Option<i64>,
    late: u32,
    stats: Stats,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // The protected values stay consistent even if a holder panicked.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Plays one channel until dropped. Dropping waits for the stream to close, so
/// the tuner is free afterwards.
pub struct Player {
    shared: Arc<Shared>,
    audio: Option<Arc<AudioQueue>>,
    reader: Option<JoinHandle<()>>,
    presenter: Option<JoinHandle<()>>,
}

/// Read access to a player from the interface thread.
#[derive(Clone)]
pub struct Viewer {
    shared: Arc<Shared>,
    audio: Option<Arc<AudioQueue>>,
}

impl Player {
    pub fn start(
        open: OpenFn,
        audio: Option<Arc<AudioQueue>>,
        sound: SoundChoice,
        subtitle: subtitle::Choice,
    ) -> Self {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            interrupt: Mutex::new(None),
            status: Mutex::new(Status::Connecting),
            tracks: Mutex::default(),
            audio_playing: AtomicU32::new(0),
            sound: Mutex::new(sound),
            subtitle: Mutex::new(subtitle),
            subtitles: Mutex::default(),
            frames: Mutex::default(),
            room: Condvar::new(),
            errors: AtomicU64::new(0),
            graphics_card: AtomicBool::new(false),
            waiting: AtomicU32::new(0),
            silent: AtomicBool::new(audio.is_none()),
        });
        if let Some(audio) = &audio {
            audio.clear();
        }
        let reader = {
            let (shared, audio) = (shared.clone(), audio.clone());
            std::thread::spawn(move || read_loop(&open, &shared, audio.as_deref()))
        };
        // Only Android has decoders that show pictures themselves.
        let presenter = cfg!(target_os = "android").then(|| {
            let viewer = Viewer {
                shared: shared.clone(),
                audio: audio.clone(),
            };
            std::thread::spawn(move || viewer.present())
        });
        Self {
            shared,
            audio,
            reader: Some(reader),
            presenter,
        }
    }

    pub fn viewer(&self) -> Viewer {
        Viewer {
            shared: self.shared.clone(),
            audio: self.audio.clone(),
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(interrupt) = lock(&self.shared.interrupt).as_ref() {
            interrupt();
        }
        // Taking the lock makes sure a decoder about to wait sees the flag.
        lock(&self.shared.frames).ready.clear();
        self.shared.room.notify_all();
        for thread in [self.reader.take(), self.presenter.take()]
            .into_iter()
            .flatten()
        {
            // A panic was already reported by the thread itself.
            let _ = thread.join();
        }
        if let Some(audio) = &self.audio {
            audio.clear();
        }
    }
}

impl Viewer {
    pub fn status(&self) -> Status {
        lock(&self.shared.status).clone()
    }

    pub fn tracks(&self) -> Vec<Track> {
        lock(&self.shared.tracks).clone()
    }

    /// Switches sound track now if this choice calls for a different one.
    pub fn set_sound(&self, choice: SoundChoice) {
        *lock(&self.shared.sound) = choice;
    }

    /// Switches subtitles, or turns them off.
    pub fn set_subtitle(&self, choice: subtitle::Choice) {
        *lock(&self.shared.subtitle) = choice;
    }

    /// The subtitle to put on screen, if that changed since the last call. It
    /// keeps the time of the last picture asked for.
    pub fn subtitle(&self) -> Option<Option<Arc<Content>>> {
        let clock = lock(&self.shared.frames).clock?;
        lock(&self.shared.subtitles).change(clock)
    }

    /// The sound track being played.
    pub fn audio_track(&self) -> Option<u16> {
        match self.shared.audio_playing.load(Ordering::SeqCst) {
            0 => None,
            pid => Some(pid as u16),
        }
    }

    pub fn stats(&self) -> Stats {
        Stats {
            decode_errors: self.shared.errors.load(Ordering::Relaxed),
            graphics_card: self.shared.graphics_card.load(Ordering::Relaxed),
            ..lock(&self.shared.frames).stats
        }
    }

    pub fn output(&self) -> Output {
        let f = lock(&self.shared.frames);
        let current = f.current.as_ref().map(|c| &c.frame);
        match f.ready.front().or(current) {
            None => Output::Nothing,
            Some(frame) if frame.kept.is_some() => Output::Screen(frame.aspect),
            Some(_) => Output::Viewer,
        }
    }

    /// The time in the broadcast at `now`, or `None` while sound is buffering.
    fn clock(&self, f: &mut Frames, now: Instant) -> Option<i64> {
        let sound = self.audio.as_ref().and_then(|a| a.clock(now));
        match sound {
            Some(clock) => Some(clock),
            None if self.shared.silent.load(Ordering::Relaxed)
                || self.audio.as_ref().is_some_and(|a| a.is_lost()) =>
            {
                f.own_clock(now)
            }
            None => None,
        }
    }

    /// Holds sound back if pictures keep coming this much too late.
    fn note_lateness(&self, f: &mut Frames, lateness: i64) {
        if lateness > SECOND / 10 && lateness < 10 * SECOND {
            f.late += 1;
            if f.late >= LATE_LIMIT {
                f.late = 0;
                if let Some(audio) = &self.audio {
                    audio.hold(lateness + SECOND / 10);
                }
            }
        } else {
            f.late = 0;
        }
    }

    /// Tells the decoder when to show the pictures that it keeps, until the
    /// player stops.
    fn present(&self) {
        let mut steady = Steady::default();
        while !self.shared.stop.load(Ordering::SeqCst) {
            let wait = self.present_due(&mut steady, Instant::now());
            std::thread::sleep(wait);
        }
    }

    /// Returns how long to wait before the next call.
    fn present_due(&self, steady: &mut Steady, now: Instant) -> Duration {
        const LONGEST: Duration = Duration::from_millis(10);
        let mut guard = lock(&self.shared.frames);
        let f = &mut *guard;
        if f.ready.front().is_none_or(|front| front.kept.is_none()) {
            return LONGEST;
        }
        let clock = self.clock(f, now).map(|clock| steady.smooth(clock, now));
        f.clock = clock;
        let Some(clock) = clock else {
            // Sound is still buffering: show the first picture straight away.
            if f.current.is_none() {
                f.show_kept(now);
                self.shared.room.notify_all();
            }
            return LONGEST;
        };
        while let Some(front) = f.ready.front()
            && front.kept.is_some()
        {
            let early = front.pts.unwrap_or(clock) - clock;
            // Far in the future means the timestamps jumped, not that it is
            // early.
            if (NOTICE..3 * SECOND).contains(&early) {
                return ticks_to_time(early - NOTICE).clamp(Duration::from_millis(1), LONGEST);
            }
            self.shared.room.notify_all();
            let next = f.ready.get(1).and_then(|next| next.pts);
            if early < 0 && next.is_some_and(|next| next <= clock) {
                f.ready.pop_front();
                f.stats.skipped += 1;
                continue;
            }
            self.note_lateness(f, -early);
            let ahead = if early < 3 * SECOND { early.max(0) } else { 0 };
            f.show_kept(now + ticks_to_time(ahead));
        }
        LONGEST
    }

    /// The picture due at `now`, or `None` if it is already on screen or the
    /// decoder shows it.
    pub fn picture(&self, now: Instant) -> Option<Picture> {
        let mut guard = lock(&self.shared.frames);
        let f = &mut *guard;
        let current = f.current.as_ref().map(|c| &c.frame);
        if f.ready
            .front()
            .or(current)
            .is_some_and(|frame| frame.kept.is_some())
        {
            return None;
        }
        let clock = self.clock(f, now);
        f.clock = clock;
        let Some(clock) = clock else {
            // Sound is still buffering: show the first picture straight away.
            if f.current.is_some() {
                return None;
            }
            let frame = f.ready.front()?.clone();
            let picture = Picture {
                frame,
                second_field: false,
            };
            f.current = Some(picture.clone());
            return Some(picture);
        };

        let mut next = None;
        let mut lateness = 0;
        while let Some(front) = f.ready.front() {
            let pts = front.pts.unwrap_or(clock);
            // Far in the future means the timestamps jumped, not that it is
            // early. Even so, it must not replace a picture that is due now.
            if pts > clock && (next.is_some() || pts - clock < 3 * SECOND) {
                break;
            }
            if next.is_some() {
                f.stats.skipped += 1;
            }
            lateness = clock - pts;
            next = f.ready.pop_front();
        }
        if let Some(frame) = next {
            self.shared.room.notify_all();
            self.note_lateness(f, lateness);
            f.stats.shown += 1;
            let picture = Picture {
                second_field: frame.is_second_field(clock),
                frame,
            };
            f.current = Some(picture.clone());
            return Some(picture);
        }
        let current = f.current.as_mut()?;
        if !current.second_field && current.frame.is_second_field(clock) {
            current.second_field = true;
            return Some(current.clone());
        }
        None
    }
}

fn ticks_to_time(ticks: i64) -> Duration {
    Duration::from_micros(ticks.max(0) as u64 * 100 / 9)
}

/// Evens out the clock of the sound, which wavers by some milliseconds. Pictures
/// timed with it directly would miss a refresh of the screen now and then.
#[derive(Default)]
struct Steady {
    at: Option<(i64, Instant)>,
}

impl Steady {
    /// Anything more is a jump, to be followed at once.
    const MOST: i64 = SECOND / 25;

    fn smooth(&mut self, clock: i64, now: Instant) -> i64 {
        let expected = self.at.map(|(clock, at)| {
            clock + (now.saturating_duration_since(at).as_micros() as i64) * 9 / 100
        });
        let clock = match expected {
            Some(expected) if (clock - expected).abs() < Self::MOST => {
                expected + (clock - expected) / 32
            }
            _ => clock,
        };
        self.at = Some((clock, now));
        clock
    }
}

impl Frames {
    fn show_kept(&mut self, at: Instant) {
        let Some(frame) = self.ready.pop_front() else {
            return;
        };
        if let Some(kept) = &frame.kept {
            kept.show(at);
        }
        self.stats.shown += 1;
        self.current = Some(Picture {
            frame,
            second_field: false,
        });
    }

    /// Drops pictures nobody collected in time. Returns whether any were.
    fn drop_stale(&mut self, clock: i64) -> bool {
        let before = self.ready.len();
        while let Some(pts) = self.ready.front().and_then(|f| f.pts)
            && (STALE..10 * SECOND).contains(&(clock - pts))
        {
            self.ready.pop_front();
        }
        let dropped = before - self.ready.len();
        self.stats.skipped += dropped as u64;
        dropped > 0
    }

    fn own_clock(&mut self, now: Instant) -> Option<i64> {
        let next = self.ready.front().and_then(|f| f.pts);
        if let Some((pts, at)) = self.epoch {
            let clock = pts + (now.saturating_duration_since(at).as_micros() as i64) * 9 / 100;
            if next.is_none_or(|next| (next - clock).abs() < SECOND) {
                return Some(clock);
            }
        }
        let next = next?;
        self.epoch = Some((next, now));
        Some(next)
    }
}

impl Frame {
    fn is_second_field(&self, clock: i64) -> bool {
        // Interlaced broadcasts have 25 or 30 frames a second. Splitting at
        // 1/50 s serves both.
        self.interlaced && self.pts.is_some_and(|pts| clock - pts >= SECOND / 50)
    }
}

/// Turns broadcast timestamps into one timeline that never jumps.
///
/// Broadcast timestamps wrap at 33 bits, and restart when a channel changes
/// source. Picture and sound reach a restart at different moments, so each
/// track moves to the new time base when it gets there. Both use the same
/// base, which keeps them in sync.
#[derive(Default)]
struct Timeline {
    tracks: HashMap<u16, Position>,
    /// The newest time base: a broadcast timestamp and its place here.
    base: Option<(i64, i64)>,
    generation: u32,
}

#[derive(Clone, Copy)]
struct Position {
    raw: i64,
    time: i64,
    generation: u32,
}

impl Timeline {
    fn place(&mut self, pid: u16, raw: u64) -> i64 {
        let raw = raw as i64;
        let (base_raw, base_time) = *self.base.get_or_insert((raw, raw));
        let on_base = base_time + difference(raw, base_raw);
        let mut position = Position {
            raw,
            time: on_base,
            generation: self.generation,
        };
        if let Some(last) = self.tracks.get(&pid) {
            let step = difference(raw, last.raw);
            if step.abs() <= SECOND {
                position.time = last.time + step;
                position.generation = last.generation;
            } else if last.generation == self.generation {
                // First track to reach a restart, so it sets the new base.
                self.generation += 1;
                position.time = last.time + SECOND / 50;
                position.generation = self.generation;
            }
        }
        if position.generation == self.generation {
            self.base = Some((raw, position.time));
        }
        self.tracks.insert(pid, position);
        position.time
    }

    /// Where a subtitle belongs. Subtitles must not count as a track: their
    /// long pauses would look like restarts. Without a sensible timestamp they
    /// belong to the newest picture or sound.
    fn subtitle(&self, raw: Option<u64>) -> Option<i64> {
        let (base_raw, base_time) = self.base?;
        let ahead = raw.map_or(0, |raw| difference(raw as i64, base_raw));
        let sensible = ahead.abs() < 10 * SECOND;
        Some(base_time + if sensible { ahead } else { 0 })
    }
}

/// `a - b` for timestamps that wrap at 33 bits.
fn difference(a: i64, b: i64) -> i64 {
    const WRAP: i64 = 1 << 33;
    let d = (a - b).rem_euclid(WRAP);
    if d >= WRAP / 2 { d - WRAP } else { d }
}

/// The code used to compare languages. Broadcasters use either of two codes for
/// some languages, such as `ger` and `deu`.
pub fn language_code(code: &str) -> String {
    let code = code.to_lowercase();
    match code.as_str() {
        "alb" => "sqi",
        "arm" => "hye",
        "baq" => "eus",
        "chi" => "zho",
        "cze" => "ces",
        "dut" => "nld",
        "fre" => "fra",
        "geo" => "kat",
        "ger" => "deu",
        "gre" => "ell",
        "ice" => "isl",
        "mac" => "mkd",
        "per" => "fas",
        "rum" => "ron",
        "scc" => "srp",
        "scr" => "hrv",
        "slo" => "slk",
        "wel" => "cym",
        other => other,
    }
    .to_owned()
}

/// The track chosen for the channel, else the best language match, else the
/// broadcaster's first. Channels sometimes renumber their tracks, so a choice
/// also matches by language alone.
fn pick_audio<'a>(tracks: &'a [Track], choice: &SoundChoice) -> Option<&'a Track> {
    let playable = || tracks.iter().filter(|t| t.codec.is_audio());
    let code = |language: &Option<String>| language.as_deref().map(language_code);
    let speaks = |language: &str| {
        let wanted = Some(language_code(language));
        playable().find(|t| code(&t.language) == wanted)
    };
    let chosen = choice.track.as_ref().and_then(|(pid, language)| {
        playable()
            .find(|t| t.pid == *pid && code(&t.language) == code(language))
            .or_else(|| speaks(language.as_deref()?))
    });
    chosen
        .or_else(|| choice.languages.iter().find_map(|l| speaks(l)))
        .or_else(|| playable().next())
}

struct Unit {
    codec: Codec,
    data: Vec<u8>,
    pts: Option<i64>,
}

fn read_loop(open: &OpenFn, shared: &Shared, audio: Option<&AudioQueue>) {
    while !shared.stop.load(Ordering::SeqCst) {
        let problem = match open(&mut |stop| {
            // Stopping may have been requested while connecting.
            if shared.stop.load(Ordering::SeqCst) {
                stop();
            }
            *lock(&shared.interrupt) = Some(stop);
            if shared.stop.load(Ordering::SeqCst)
                && let Some(stop) = lock(&shared.interrupt).as_ref()
            {
                stop();
            }
        }) {
            Ok(stream) => play_stream(stream, shared, audio),
            Err(problem) => problem,
        };
        if shared.stop.load(Ordering::SeqCst) {
            return;
        }
        *lock(&shared.status) = Status::Problem(problem);
        let retry = Instant::now() + RETRY_DELAY;
        while Instant::now() < retry {
            if shared.stop.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Plays until the stream ends, and returns why it did.
fn play_stream(
    mut stream: Box<dyn Read + Send>,
    shared: &Shared,
    audio: Option<&AudioQueue>,
) -> String {
    let (send, receive) = sync_channel(WAITING_UNITS);
    {
        // Pictures left from before a reconnection have unrelated timestamps.
        let mut frames = lock(&shared.frames);
        frames.ready.clear();
        frames.epoch = None;
        shared.waiting.store(0, Ordering::SeqCst);
        shared.ended.store(false, Ordering::SeqCst);
        lock(&shared.subtitles).follow(0);
    }
    std::thread::scope(|scope| {
        scope.spawn(|| video_loop(receive, shared, audio));
        let mut session = Session::new(shared, audio, send);
        let mut buf = vec![0; 64 * 1024];
        let reason = loop {
            match stream.read(&mut buf) {
                Ok(0) => break "The receiver ended the stream".to_owned(),
                Ok(n) => session.push(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => break format!("The stream was interrupted: {e}"),
            }
            if shared.stop.load(Ordering::SeqCst) {
                break String::new();
            }
        };
        // The sound runs dry first, and then pictures would never be due. The
        // video thread must not wait for that.
        shared.ended.store(true, Ordering::SeqCst);
        reason
        // Dropping the session closes the channel, which ends the video thread.
    })
}

struct Session<'a> {
    shared: &'a Shared,
    audio: Option<&'a AudioQueue>,
    video: SyncSender<Unit>,
    demuxer: Demuxer,
    timeline: Timeline,
    video_track: Option<Track>,
    audio_track: Option<u16>,
    decoder: Option<AudioDecoder>,
    subtitles: Vec<(subtitle::Id, subtitle::Decoder)>,
    /// Pictures received since the last sound.
    soundless: u32,
}

impl<'a> Session<'a> {
    fn new(shared: &'a Shared, audio: Option<&'a AudioQueue>, video: SyncSender<Unit>) -> Self {
        Self {
            shared,
            audio,
            video,
            demuxer: Demuxer::new(),
            timeline: Timeline::default(),
            video_track: None,
            audio_track: None,
            decoder: None,
            subtitles: Vec::new(),
            soundless: 0,
        }
    }

    fn push(&mut self, data: &[u8]) {
        let mut events = Vec::new();
        self.demuxer.push(data, |e| events.push(e));
        for event in events {
            match event {
                Event::Tracks(tracks) => self.set_tracks(tracks),
                Event::Pes(pes) => self.unit(pes),
            }
        }
        let encrypted = self.demuxer.scrambled_packets() > ENCRYPTED_PACKETS
            || self.demuxer.unreadable_units() > UNREADABLE_UNITS;
        if encrypted && lock(&self.shared.frames).current.is_none() {
            *lock(&self.shared.status) =
                Status::Problem("The receiver is sending this channel encrypted".into());
        }
    }

    fn set_tracks(&mut self, tracks: Vec<Track>) {
        self.video_track = tracks.iter().find(|t| t.codec.is_video()).cloned();
        self.audio_track = None;
        self.subtitles.clear();
        self.soundless = 0;
        let has_audio = tracks.iter().any(|t| t.codec.is_audio());
        self.shared
            .silent
            .store(self.audio.is_none() || !has_audio, Ordering::SeqCst);
        if let Some(t) = &self.video_track
            && video::decoder(t.codec).is_none()
        {
            *lock(&self.shared.status) =
                Status::Problem(format!("{:?} video is not supported yet", t.codec));
        }
        *lock(&self.shared.tracks) = tracks;
    }

    fn unit(&mut self, pes: Pes) {
        if let Some(track) = self.video_track.as_ref().filter(|t| t.pid == pes.pid) {
            let pts = pes.pts.map(|pts| self.timeline.place(pes.pid, pts));
            // When the decoder is ten seconds behind, losing pictures is the
            // only way to catch up. Blocking would stop the sound as well.
            let unit = Unit {
                codec: track.codec,
                data: pes.data,
                pts,
            };
            // Counted first, so that the decoder cannot take it off too early.
            self.shared.waiting.fetch_add(1, Ordering::SeqCst);
            if self.video.try_send(unit).is_err() {
                self.shared.waiting.fetch_sub(1, Ordering::SeqCst);
            }
            self.soundless = self.soundless.saturating_add(1);
            if self.soundless == SOUNDLESS_UNITS {
                self.shared.silent.store(true, Ordering::SeqCst);
            }
            return;
        }
        self.choose_subtitles();
        if let Some(time) = self.timeline.subtitle(pes.pts) {
            for (index, (id, decoder)) in self.subtitles.iter_mut().enumerate() {
                if id.pid == pes.pid {
                    let mut cues = Vec::new();
                    decoder.decode(&pes.data, time, &mut cues);
                    let mut screen = lock(&self.shared.subtitles);
                    cues.into_iter().for_each(|cue| screen.push(index, cue));
                }
            }
        }
        self.choose_audio();
        if self.audio_track == Some(pes.pid)
            && let (Some(decoder), Some(audio)) = (&mut self.decoder, self.audio)
        {
            let pts = pes.pts.map(|pts| self.timeline.place(pes.pid, pts));
            let mut out = Vec::new();
            decoder.decode(&pes.data, pts, &mut out);
            for pcm in &out {
                audio.push(pcm);
            }
            if !out.is_empty() {
                self.soundless = 0;
                self.shared.silent.store(false, Ordering::SeqCst);
            }
        }
    }

    /// Follows the choice, which can change at any time.
    fn choose_subtitles(&mut self) {
        let tracks = self.demuxer.tracks();
        let wanted = subtitle::pick(tracks, &lock(&self.shared.subtitle));
        if self.subtitles.iter().map(|(id, _)| id).eq(&wanted) {
            return;
        }
        lock(&self.shared.subtitles).follow(wanted.len());
        self.subtitles = wanted
            .into_iter()
            .filter_map(|id| Some((id.clone(), subtitle::Decoder::new(tracks, &id)?)))
            .collect();
    }

    fn choose_audio(&mut self) {
        let Some(track) = pick_audio(self.demuxer.tracks(), &lock(&self.shared.sound)) else {
            return;
        };
        if self.audio_track == Some(track.pid) {
            return;
        }
        if self.audio_track.is_some()
            && let Some(audio) = self.audio
        {
            audio.clear();
        }
        self.audio_track = Some(track.pid);
        self.shared
            .audio_playing
            .store(track.pid.into(), Ordering::SeqCst);
        self.decoder = AudioDecoder::new(track.codec);
    }
}

/// Whether decoding is falling behind: pictures wait to be decoded while hardly
/// any are ready. Few ready pictures alone may only mean a slow delivery.
fn must_hurry(hurrying: bool, waiting: u32, ready: usize) -> bool {
    if hurrying {
        ready < READY_FRAMES - 1
    } else {
        waiting >= 10 && ready <= 1
    }
}

fn video_loop(units: Receiver<Unit>, shared: &Shared, audio: Option<&AudioQueue>) {
    let mut decoder: Option<(Codec, Box<dyn video::VideoDecoder>)> = None;
    let mut out = Vec::new();
    let mut counted = 0;
    let mut hurry = false;
    loop {
        // Pictures become ready between units as well.
        let unit = match units.recv_timeout(COLLECT) {
            Ok(unit) => unit,
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {
                if let Some((_, decoder)) = &mut decoder {
                    decoder.collect(&mut out);
                }
                if !hand_over(&mut out, shared, audio) {
                    return;
                }
                continue;
            }
        };
        let waiting = shared.waiting.fetch_sub(1, Ordering::SeqCst) - 1;
        if decoder
            .as_ref()
            .is_none_or(|(codec, _)| *codec != unit.codec)
        {
            decoder = video::decoder(unit.codec).map(|d| (unit.codec, d));
            counted = 0;
        }
        let Some((_, decoder)) = &mut decoder else {
            continue;
        };
        hurry = must_hurry(hurry, waiting, lock(&shared.frames).ready.len());
        decoder.hurry(hurry);
        decoder.decode(&unit.data, unit.pts, &mut out);
        let errors = decoder.errors();
        shared.errors.fetch_add(errors - counted, Ordering::Relaxed);
        counted = errors;
        shared
            .graphics_card
            .store(decoder.on_graphics_card(), Ordering::Relaxed);
        if !hand_over(&mut out, shared, audio) {
            return;
        }
    }
}

/// Passes frames on as soon as there is room. Returns `false` if the player
/// stops or the stream has ended.
fn hand_over(out: &mut Vec<Frame>, shared: &Shared, audio: Option<&AudioQueue>) -> bool {
    let over = || shared.stop.load(Ordering::SeqCst) || shared.ended.load(Ordering::SeqCst);
    for frame in out.drain(..) {
        let mut frames = lock(&shared.frames);
        while frames.ready.len() >= READY_FRAMES {
            if over() {
                return false;
            }
            if let Some(clock) = audio.and_then(|a| a.clock(Instant::now()))
                && frames.drop_stale(clock)
            {
                break;
            }
            (frames, _) = shared
                .room
                .wait_timeout(frames, Duration::from_millis(50))
                .unwrap_or_else(PoisonError::into_inner);
        }
        if over() {
            return false;
        }
        frames.ready.push_back(Arc::new(frame));
        drop(frames);
        let mut status = lock(&shared.status);
        if *status != Status::Playing {
            *status = Status::Playing;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::tests::{play, queue};

    fn frame(pts: i64, interlaced: bool) -> Arc<Frame> {
        Arc::new(Frame {
            width: 2,
            height: 2,
            planes: [vec![0; 4], vec![0], vec![0]].map(video::Samples::Bytes),
            bit_depth: 8,
            colour: video::Colour::usual(2),
            interlaced,
            lower_first: false,
            aspect: None,
            pts: Some(pts),
            kept: None,
        })
    }

    fn viewer(audio: Option<Arc<AudioQueue>>, frames: Vec<Arc<Frame>>) -> Viewer {
        Viewer {
            shared: Arc::new(Shared {
                stop: AtomicBool::new(false),
                ended: AtomicBool::new(false),
                interrupt: Mutex::new(None),
                status: Mutex::new(Status::Connecting),
                tracks: Mutex::default(),
                audio_playing: AtomicU32::new(0),
                sound: Mutex::default(),
                subtitle: Mutex::default(),
                subtitles: Mutex::default(),
                frames: Mutex::new(Frames {
                    ready: frames.into(),
                    ..Frames::default()
                }),
                room: Condvar::new(),
                errors: AtomicU64::new(0),
                graphics_card: AtomicBool::new(false),
                waiting: AtomicU32::new(0),
                silent: AtomicBool::new(audio.is_none()),
            }),
            audio,
        }
    }

    #[test]
    fn does_not_wait_for_room_once_the_stream_has_ended() {
        // The sound has run dry, so none of these pictures is ever due.
        let full = (0..READY_FRAMES as i64).map(|n| frame(n * 3600, false));
        let v = viewer(Some(Arc::new(queue())), full.collect());
        v.shared.ended.store(true, Ordering::SeqCst);
        let mut out = vec![Arc::into_inner(frame(SECOND, false)).unwrap()];
        assert!(!hand_over(&mut out, &v.shared, v.audio.as_deref()));
    }

    fn shown(v: &Viewer, now: Instant) -> Option<(i64, bool)> {
        v.picture(now)
            .map(|p| (p.frame.pts.unwrap(), p.second_field))
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn follows_the_sound_and_skips_late_pictures() {
        let audio = Arc::new(queue());
        let v = viewer(
            Some(audio.clone()),
            (0..5).map(|n| frame(n * 1800, false)).collect(),
        );
        let t = Instant::now();
        // The first picture appears while sound is still buffering.
        assert_eq!(shown(&v, t), Some((0, false)));
        assert_eq!(shown(&v, t), None);
        audio.push(&crate::audio::Pcm {
            rate: 48_000,
            samples: vec![0.0; 96_000],
            pts: Some(0),
        });
        play(&audio, 10, t);
        assert_eq!(shown(&v, t + ms(1)), Some((0, false)));
        assert_eq!(shown(&v, t + ms(10)), None);
        assert_eq!(shown(&v, t + ms(21)), Some((1800, false)));
        assert_eq!(shown(&v, t + ms(65)), Some((5400, false)));
        assert_eq!(v.stats().skipped, 1);
    }

    #[test]
    fn shows_both_fields_of_interlaced_pictures() {
        let v = viewer(None, vec![frame(0, true), frame(3600, true)]);
        let t = Instant::now();
        assert_eq!(shown(&v, t), Some((0, false)));
        assert_eq!(shown(&v, t + ms(10)), None);
        assert_eq!(shown(&v, t + ms(21)), Some((0, true)));
        assert_eq!(shown(&v, t + ms(30)), None);
        assert_eq!(shown(&v, t + ms(41)), Some((3600, false)));
    }

    #[test]
    fn follows_a_timestamp_jump_without_sound() {
        let v = viewer(None, vec![frame(0, false), frame(900_000_000, false)]);
        let t = Instant::now();
        assert_eq!(shown(&v, t), Some((0, false)));
        assert_eq!(shown(&v, t + ms(20)), Some((900_000_000, false)));
    }

    #[test]
    fn picture_carries_on_when_no_sound_arrives() {
        let audio = Arc::new(queue());
        let v = viewer(Some(audio.clone()), Vec::new());
        let (send, _receive) = sync_channel(1);
        let mut session = Session::new(&v.shared, Some(&audio), send);
        session.set_tracks(vec![
            Track {
                pid: 1,
                codec: Codec::Mpeg2Video,
                language: None,
                services: Vec::new(),
            },
            Track {
                pid: 2,
                codec: Codec::Mp2,
                language: None,
                services: Vec::new(),
            },
        ]);
        for n in 0..u64::from(SOUNDLESS_UNITS) {
            assert!(!v.shared.silent.load(Ordering::SeqCst));
            session.unit(Pes {
                pid: 1,
                pts: Some(n * 3600),
                data: Vec::new(),
                damaged: false,
            });
        }
        assert!(v.shared.silent.load(Ordering::SeqCst));
    }

    #[test]
    fn hurries_only_while_decoding_falls_behind() {
        assert!(!must_hurry(false, 0, 0));
        assert!(!must_hurry(false, 50, 6));
        assert!(must_hurry(false, 10, 1));
        // Keeps going until there is some reserve again.
        assert!(must_hurry(true, 0, 3));
        assert!(!must_hurry(true, 40, READY_FRAMES));
    }

    #[test]
    fn timeline_continues_past_the_wrap() {
        let mut t = Timeline::default();
        let top = (1 << 33) - 100;
        assert_eq!(t.place(1, top), top as i64);
        assert_eq!(t.place(1, 50), top as i64 + 150);
        assert_eq!(t.place(2, top), top as i64);
    }

    #[test]
    fn timeline_keeps_tracks_in_sync_across_a_restart() {
        const PICTURE: u16 = 1;
        const SOUND: u16 = 2;
        let mut t = Timeline::default();
        t.place(PICTURE, 900_000);
        t.place(SOUND, 850_000);
        // The picture restarts first, while sound continues on the old base.
        let picture = t.place(PICTURE, 100_000);
        assert_eq!(picture, 901_800);
        assert_eq!(t.place(SOUND, 852_000), 852_000);
        // Sound restarts 20 000 ticks before the picture did, as broadcast.
        assert_eq!(t.place(SOUND, 80_000), picture - 20_000);
        // Reordered pictures step back slightly without counting as a restart.
        assert_eq!(t.place(PICTURE, 98_200), picture - 1_800);
    }

    #[test]
    fn subtitles_follow_the_picture() {
        let mut t = Timeline::default();
        assert_eq!(t.subtitle(Some(500)), None);
        t.place(1, 900_000);
        assert_eq!(t.subtitle(Some(990_000)), Some(990_000));
        assert_eq!(t.subtitle(Some(810_000)), Some(810_000));
        // Missing, or nowhere near.
        assert_eq!(t.subtitle(None), Some(900_000));
        assert_eq!(t.subtitle(Some(5_000_000)), Some(900_000));
        // They move to the new time base along with the picture.
        let picture = t.place(1, 100_000);
        assert_eq!(t.subtitle(Some(145_000)), Some(picture + 45_000));
    }

    #[test]
    fn picks_sound_by_language() {
        let track = |pid, codec, language: Option<&str>| Track {
            pid,
            codec,
            language: language.map(Into::into),
            services: Vec::new(),
        };
        let tracks = [
            track(1, Codec::H264, None),
            track(2, Codec::Mp2, Some("eng")),
            track(3, Codec::Mp2, Some("ger")),
            track(4, Codec::Ac3, Some("deu")),
            track(5, Codec::DvbSubtitle, Some("fra")),
            track(6, Codec::Ac3, Some("qaf")),
        ];
        let pick = |chosen: Option<(u16, &str)>, languages: &[&str]| {
            let choice = SoundChoice {
                track: chosen.map(|(pid, language)| (pid, Some(language.into()))),
                languages: languages.iter().map(|l| (*l).into()).collect(),
            };
            pick_audio(&tracks, &choice).unwrap().pid
        };
        assert_eq!(pick(None, &[]), 2);
        assert_eq!(pick(None, &["deu"]), 3); // The same language as "ger".
        assert_eq!(pick(None, &["ita", "deu", "eng"]), 3);
        assert_eq!(pick(None, &["fra"]), 2); // Only subtitles are French.
        assert_eq!(pick(None, &["qaf", "deu"]), 6);
        assert_eq!(pick(Some((4, "deu")), &["eng"]), 4);
        assert_eq!(pick(Some((9, "qaf")), &["deu"]), 6); // Renumbered.
        assert_eq!(pick(Some((2, "ita")), &["deu"]), 3); // Now another language.
        assert!(pick_audio(&tracks[..1], &SoundChoice::default()).is_none());
    }

    #[test]
    fn reports_problems_and_stops_promptly() {
        let player = Player::start(
            Box::new(|_| Err("no signal".into())),
            None,
            SoundChoice::default(),
            subtitle::Choice::Off,
        );
        let viewer = player.viewer();
        std::thread::sleep(ms(50));
        assert_eq!(viewer.status(), Status::Problem("no signal".into()));
        let t = Instant::now();
        drop(player);
        assert!(t.elapsed() < ms(500));
    }

    #[test]
    fn interrupts_a_stream_that_hangs() {
        struct Hang(Receiver<()>);
        impl Read for Hang {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                // Ends when the sender sends or is dropped.
                let _ = self.0.recv();
                Ok(0)
            }
        }
        let player = Player::start(
            Box::new(|connected| {
                let (send, receive) = sync_channel(4);
                connected(Box::new(move || {
                    let _ = send.try_send(());
                }));
                Ok(Box::new(Hang(receive)))
            }),
            None,
            SoundChoice::default(),
            subtitle::Choice::Off,
        );
        std::thread::sleep(ms(50));
        let t = Instant::now();
        drop(player);
        assert!(t.elapsed() < ms(500));
    }
}
