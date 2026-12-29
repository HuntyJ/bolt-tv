//! Decodes a recording as fast as possible and reports what it found.
//!
//! cargo run --release -p bolt-media --example probe -- recording.ts

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use bolt_media::audio::AudioDecoder;
use bolt_media::ts::{Demuxer, Event};
use bolt_media::video;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args().nth(1).ok_or("usage: probe <file.ts>")?;
    let input = std::fs::read(path)?;

    let mut demuxer = Demuxer::new();
    let mut events = Vec::new();
    let started = Instant::now();
    for chunk in input.chunks(64 * 1024) {
        demuxer.push(chunk, |e| events.push(e));
    }
    demuxer.finish(|e| events.push(e));
    println!("demuxed {} bytes in {:?}", input.len(), started.elapsed());
    println!("encrypted packets: {}", demuxer.scrambled_packets());

    let mut units: BTreeMap<u16, Vec<_>> = BTreeMap::new();
    for event in events {
        if let Event::Pes(pes) = event {
            units.entry(pes.pid).or_default().push(pes);
        }
    }
    for track in demuxer.tracks() {
        let units = units.remove(&track.pid).unwrap_or_default();
        let damaged = units.iter().filter(|u| u.damaged).count();
        println!("\n{track:?}\n  {} units, {damaged} damaged", units.len());
        let started = Instant::now();
        if let Some(mut decoder) = AudioDecoder::new(track.codec) {
            let mut out = Vec::new();
            for u in &units {
                decoder.decode(&u.data, u.pts.map(|p| p as i64), &mut out);
            }
            let ticks: i64 = out.iter().map(|p| p.duration()).sum();
            let peak = out
                .iter()
                .flat_map(|p| &p.samples)
                .fold(0f32, |m, s| m.max(s.abs()));
            println!(
                "  {:.2}s of audio in {:?}, {} errors, peak {peak:.3}, first pts {:?}",
                ticks as f64 / 90_000.0,
                started.elapsed(),
                decoder.errors(),
                out.first().and_then(|p| p.pts),
            );
        } else if let Some(mut decoder) = video::decoder(track.codec) {
            let mut out = Vec::new();
            let mut slowest = Duration::ZERO;
            for u in &units {
                let unit = Instant::now();
                decoder.decode(&u.data, u.pts.map(|p| p as i64), &mut out);
                slowest = slowest.max(unit.elapsed());
            }
            decoder.flush(&mut out);
            let elapsed = started.elapsed();
            let mut steps: BTreeMap<i64, u32> = BTreeMap::new();
            for pair in out.windows(2) {
                if let (Some(a), Some(b)) = (pair[0].pts, pair[1].pts) {
                    *steps.entry(b - a).or_default() += 1;
                }
            }
            if let Some(f) = out.first() {
                println!(
                    "  {}x{} {} bit, interlaced: {}, first pts {:?}",
                    f.width, f.height, f.bit_depth, f.interlaced, f.pts
                );
            }
            println!(
                "  {} frames in {elapsed:?} ({:.1} fps, slowest unit {slowest:?}), {} errors",
                out.len(),
                out.len() as f64 / elapsed.as_secs_f64(),
                decoder.errors(),
            );
            println!("  timestamp steps: {steps:?}");
        }
    }
    Ok(())
}
