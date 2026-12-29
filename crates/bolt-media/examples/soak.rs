//! Plays a recording in a loop at live speed, without a window, and reports
//! how smoothly pictures arrive and how well they match the sound.
//!
//! cargo run --release -p bolt-media --example soak -- recording.ts <length in seconds> <run for> [hide]

use std::io::Read;
use std::time::{Duration, Instant};

use bolt_media::output::AudioOutput;
use bolt_media::player::{Player, SoundChoice};

struct Live {
    data: Vec<u8>,
    rate: f64,
    sent: usize,
    started: Instant,
}

impl Read for Live {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let due = Duration::from_secs_f64(self.sent as f64 / self.rate);
        std::thread::sleep(due.saturating_sub(self.started.elapsed()));
        let from = self.sent % self.data.len();
        let n = buf.len().min(self.data.len() - from).min(188 * 64);
        buf[..n].copy_from_slice(&self.data[from..from + n]);
        self.sent += n;
        Ok(n)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let data = std::fs::read(&args[1])?;
    let rate = data.len() as f64 / args[2].parse::<f64>()?;
    let run = Duration::from_secs(args[3].parse()?);
    // Stops collecting pictures for the middle third, as a hidden window does.
    let hide = args.get(4).is_some_and(|a| a == "hide");

    let output = AudioOutput::open()?;
    let queue = output.queue();
    queue.set_volume(0.0);
    let started = Instant::now();
    let player = Player::start(
        Box::new(move |_| {
            Ok(Box::new(Live {
                data: data.clone(),
                rate,
                sent: 0,
                started: Instant::now(),
            }))
        }),
        Some(queue.clone()),
        SoundChoice::default(),
        Default::default(),
    );
    let viewer = player.viewer();
    let (mut first, mut last) = (None, Instant::now());
    let (mut longest, mut worst) = (Duration::ZERO, 0);
    let mut report = 1;
    while started.elapsed() < run {
        std::thread::sleep(Duration::from_millis(4));
        let elapsed = started.elapsed();
        if elapsed.as_secs() >= report * 5 {
            println!(
                "{:>3}s {:?} longest gap {longest:?}, worst lateness {} ms",
                report * 5,
                viewer.stats(),
                worst / 90
            );
            (longest, worst) = (Duration::ZERO, 0);
            report += 1;
        }
        if hide && elapsed > run / 3 && elapsed < run * 2 / 3 {
            last = Instant::now();
            continue;
        }
        let now = Instant::now();
        if let Some(picture) = viewer.picture(now) {
            first.get_or_insert(elapsed);
            longest = longest.max(now - last);
            last = now;
            if let (Some(clock), Some(pts), false) =
                (queue.clock(now), picture.frame.pts, picture.second_field)
            {
                worst = worst.max(clock - pts);
            }
        }
    }
    println!("first picture after {first:?}");
    let closing = Instant::now();
    drop(player);
    println!("closed in {:?}", closing.elapsed());
    Ok(())
}
