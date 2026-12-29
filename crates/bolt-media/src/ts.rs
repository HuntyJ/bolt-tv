//! Minimal MPEG transport stream demuxer for single-programme live streams.
//!
//! Live streams start mid-packet, lose packets and change layout without
//! warning, so nothing in here treats malformed input as fatal.

use std::collections::HashMap;

use crate::subtitle::Service;

const PACKET: usize = 188;
const SYNC: u8 = 0x47;
/// Upper bound for one PES packet, so a lost start flag cannot grow a buffer forever.
const MAX_PES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    Mpeg2Video,
    H264,
    Hevc,
    Mp2,
    AacAdts,
    AacLatm,
    Ac3,
    Eac3,
    DvbSubtitle,
    Teletext,
}

impl Codec {
    pub fn is_video(self) -> bool {
        matches!(self, Self::Mpeg2Video | Self::H264 | Self::Hevc)
    }

    pub fn is_audio(self) -> bool {
        matches!(
            self,
            Self::Mp2 | Self::AacAdts | Self::AacLatm | Self::Ac3 | Self::Eac3
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub pid: u16,
    pub codec: Codec,
    /// ISO 639-2 code as broadcast, for example `deu`.
    pub language: Option<String>,
    /// The subtitles in this track.
    pub services: Vec<Service>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pes {
    pub pid: u16,
    /// Presentation time in 90 kHz ticks. Wraps at 33 bits.
    pub pts: Option<u64>,
    pub data: Vec<u8>,
    /// Packets were lost while this unit was being assembled.
    pub damaged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The set of tracks was announced or changed.
    Tracks(Vec<Track>),
    Pes(Pes),
}

#[derive(Default)]
struct Section {
    buf: Vec<u8>,
    active: bool,
}

#[derive(Default)]
struct PesBuffer {
    data: Vec<u8>,
    active: bool,
    damaged: bool,
}

#[derive(Default)]
pub struct Demuxer {
    pending: Vec<u8>,
    /// Packet boundaries are known.
    synced: bool,
    /// Table PIDs of every programme on the transponder. The receiver forwards
    /// the full list even though it streams only one programme.
    programmes: Vec<u16>,
    /// Table PID of the programme that is actually present.
    pmt_pid: Option<u16>,
    sections: HashMap<u16, Section>,
    streams: HashMap<u16, PesBuffer>,
    continuity: HashMap<u16, u8>,
    tracks: Vec<Track>,
    scrambled: u64,
    unreadable: u64,
}

impl Demuxer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// Packets of known tracks that arrived still encrypted.
    pub fn scrambled_packets(&self) -> u64 {
        self.scrambled
    }

    /// Units that did not begin with a valid header. Receivers can forward a
    /// channel still encrypted but marked as clear, which looks like this.
    pub fn unreadable_units(&self) -> u64 {
        self.unreadable
    }

    pub fn push(&mut self, input: &[u8], mut emit: impl FnMut(Event)) {
        let mut buf = std::mem::take(&mut self.pending);
        buf.extend_from_slice(input);
        let mut pos = 0;
        while buf.len() - pos >= PACKET {
            if buf[pos] != SYNC {
                self.synced = false;
                pos += 1;
                continue;
            }
            // 0x47 is common inside payloads, so finding the packet boundary
            // takes two sync bytes a packet apart.
            if !self.synced {
                match buf.get(pos + PACKET) {
                    None => break,
                    Some(&SYNC) => self.synced = true,
                    Some(_) => {
                        pos += 1;
                        continue;
                    }
                }
            }
            self.packet(&buf[pos..pos + PACKET], &mut emit);
            pos += PACKET;
        }
        buf.drain(..pos);
        self.pending = buf;
    }

    /// Emits units still being assembled. Call at the end of a recording.
    pub fn finish(&mut self, mut emit: impl FnMut(Event)) {
        let mut pids: Vec<u16> = self.streams.keys().copied().collect();
        pids.sort_unstable();
        for pid in pids {
            self.flush_pes(pid, &mut emit);
        }
    }

    fn packet(&mut self, p: &[u8], emit: &mut impl FnMut(Event)) {
        let transport_error = p[1] & 0x80 != 0;
        let start = p[1] & 0x40 != 0;
        let pid = u16::from(p[1] & 0x1f) << 8 | u16::from(p[2]);
        let has_payload = p[3] & 0x10 != 0;
        let has_adaptation = p[3] & 0x20 != 0;
        if transport_error || !has_payload {
            return;
        }
        let is_table = pid == 0
            || match self.pmt_pid {
                Some(pmt) => pid == pmt,
                None => self.programmes.contains(&pid),
            };
        if !is_table && !self.streams.contains_key(&pid) {
            return;
        }

        let mut offset = 4;
        let mut discontinuity = false;
        if has_adaptation {
            let len = usize::from(p[4]);
            discontinuity = len > 0 && p[5] & 0x80 != 0;
            offset += 1 + len;
        }
        if offset >= PACKET {
            return;
        }

        let counter = p[3] & 0x0f;
        let lost = match self.continuity.insert(pid, counter) {
            Some(previous) if !discontinuity => {
                if previous == counter {
                    return; // A repeated packet carries nothing new.
                }
                (previous + 1) & 0x0f != counter
            }
            _ => false,
        };

        if p[3] & 0xc0 != 0 {
            self.scrambled += 1;
            return;
        }

        let payload = &p[offset..];
        if is_table {
            self.table(pid, payload, start, lost, emit);
        } else {
            self.elementary(pid, payload, start, lost, emit);
        }
    }

    fn table(
        &mut self,
        pid: u16,
        payload: &[u8],
        start: bool,
        lost: bool,
        emit: &mut impl FnMut(Event),
    ) {
        let section = self.sections.entry(pid).or_default();
        if lost {
            section.active = false;
        }
        if start {
            let pointer = usize::from(payload[0]);
            let Some(rest) = payload.get(1 + pointer..) else {
                section.active = false;
                return;
            };
            // Bytes before the pointer finish the previous section.
            let mut done = Vec::new();
            if section.active {
                section.buf.extend_from_slice(&payload[1..1 + pointer]);
                done.append(&mut take_sections(&mut section.buf));
            }
            section.buf.clear();
            section.buf.extend_from_slice(rest);
            section.active = true;
            done.append(&mut take_sections(&mut section.buf));
            for s in done {
                self.section(pid, &s, emit);
            }
        } else if section.active {
            section.buf.extend_from_slice(payload);
            for s in take_sections(&mut section.buf) {
                self.section(pid, &s, emit);
            }
        }
    }

    fn section(&mut self, pid: u16, s: &[u8], emit: &mut impl FnMut(Event)) {
        // Long-form header is 8 bytes and the checksum 4. Ignore tables that
        // are announced ahead of time (current_next_indicator clear).
        if s.len() < 12 || crc32(s) != 0 || s[5] & 1 == 0 {
            return;
        }
        let body = &s[8..s.len() - 4];
        match (pid, s[0]) {
            (0, 0x00) => {
                self.programmes = body
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .filter(|e| e[0] != 0 || e[1] != 0)
                    .map(|e| u16::from(e[2] & 0x1f) << 8 | u16::from(e[3]))
                    .collect();
                if self.pmt_pid.is_some_and(|p| !self.programmes.contains(&p)) {
                    self.pmt_pid = None;
                }
            }
            (1.., 0x02) => {
                self.pmt_pid = Some(pid);
                let tracks = parse_pmt(body);
                if tracks != self.tracks {
                    self.streams = tracks
                        .iter()
                        .map(|t| (t.pid, self.streams.remove(&t.pid).unwrap_or_default()))
                        .collect();
                    self.tracks.clone_from(&tracks);
                    emit(Event::Tracks(tracks));
                }
            }
            _ => {}
        }
    }

    fn elementary(
        &mut self,
        pid: u16,
        payload: &[u8],
        start: bool,
        lost: bool,
        emit: &mut impl FnMut(Event),
    ) {
        if start {
            if lost && let Some(s) = self.streams.get_mut(&pid) {
                s.damaged = true;
            }
            self.flush_pes(pid, emit);
        }
        let Some(s) = self.streams.get_mut(&pid) else {
            return;
        };
        if start {
            s.active = true;
        } else if !s.active {
            return;
        } else if lost {
            s.damaged = true;
        }
        if s.data.len() + payload.len() > MAX_PES {
            s.data.clear();
            s.active = false;
            return;
        }
        s.data.extend_from_slice(payload);

        // Bounded units can be delivered now rather than when the next begins.
        if s.data.len() >= 6 {
            let len = usize::from(u16::from_be_bytes([s.data[4], s.data[5]]));
            if len != 0 && s.data.len() >= 6 + len {
                s.data.truncate(6 + len);
                self.flush_pes(pid, emit);
            }
        }
    }

    fn flush_pes(&mut self, pid: u16, emit: &mut impl FnMut(Event)) {
        let Some(s) = self.streams.get_mut(&pid) else {
            return;
        };
        let raw = std::mem::take(&mut s.data);
        let damaged = std::mem::take(&mut s.damaged);
        let active = std::mem::take(&mut s.active);
        if !active {
            return;
        }
        let Some((pts, header)) = parse_pes_header(&raw) else {
            self.unreadable += 1;
            return;
        };
        let mut data = raw;
        data.drain(..header);
        emit(Event::Pes(Pes {
            pid,
            pts,
            data,
            damaged,
        }));
    }
}

/// Removes and returns every complete section at the front of `buf`.
fn take_sections(buf: &mut Vec<u8>) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    // Table id 0xff marks stuffing up to the end of the packet.
    while buf.len() >= 3 && buf[0] != 0xff {
        let len = 3 + (usize::from(buf[1] & 0x0f) << 8 | usize::from(buf[2]));
        if buf.len() < len {
            break;
        }
        out.push(buf.drain(..len).collect());
    }
    out
}

fn parse_pmt(body: &[u8]) -> Vec<Track> {
    let mut tracks = Vec::new();
    if body.len() < 4 {
        return tracks;
    }
    let mut pos = 4 + (usize::from(body[2] & 0x0f) << 8 | usize::from(body[3]));
    while let Some(head) = body.get(pos..pos + 5) {
        let pid = u16::from(head[1] & 0x1f) << 8 | u16::from(head[2]);
        let info = usize::from(head[3] & 0x0f) << 8 | usize::from(head[4]);
        let end = (pos + 5 + info).min(body.len());
        let descriptors = parse_descriptors(&body[pos + 5..end]);
        if let Some(codec) = codec_for(head[0], &descriptors) {
            let language = descriptors
                .iter()
                .find(|(tag, d)| matches!(tag, 0x0a | 0x56 | 0x59) && d.len() >= 3)
                .map(|(_, d)| String::from_utf8_lossy(&d[..3]).to_lowercase());
            tracks.push(Track {
                pid,
                codec,
                language,
                services: subtitles(&descriptors),
            });
        }
        pos = end;
    }
    tracks
}

/// Lists the subtitles that a track's descriptors announce.
fn subtitles(descriptors: &[(u8, &[u8])]) -> Vec<Service> {
    let language = |d: &[u8]| String::from_utf8_lossy(&d[..3]).to_lowercase();
    let mut out = Vec::new();
    for (tag, d) in descriptors {
        match tag {
            0x59 => out.extend(d.as_chunks::<8>().0.iter().map(|d| Service {
                language: language(d),
                hard_of_hearing: d[3] >> 4 == 2,
                page: u16::from_be_bytes([d[4], d[5]]),
                shared_page: u16::from_be_bytes([d[6], d[7]]),
            })),
            // Teletext also lists its other pages here.
            0x56 => out.extend(d.as_chunks::<5>().0.iter().filter_map(|d| {
                let magazine = match d[3] & 7 {
                    0 => 8,
                    n => u16::from(n),
                };
                let page = magazine << 8 | u16::from(d[4]);
                matches!(d[3] >> 3, 2 | 5).then(|| Service {
                    language: language(d),
                    hard_of_hearing: d[3] >> 3 == 5,
                    page,
                    shared_page: page,
                })
            })),
            _ => {}
        }
    }
    out
}

fn parse_descriptors(mut d: &[u8]) -> Vec<(u8, &[u8])> {
    let mut out = Vec::new();
    while d.len() >= 2 {
        let len = usize::from(d[1]);
        let Some(body) = d.get(2..2 + len) else {
            break;
        };
        out.push((d[0], body));
        d = &d[2 + len..];
    }
    out
}

fn codec_for(stream_type: u8, descriptors: &[(u8, &[u8])]) -> Option<Codec> {
    Some(match stream_type {
        0x01 | 0x02 => Codec::Mpeg2Video,
        0x03 | 0x04 => Codec::Mp2,
        0x0f => Codec::AacAdts,
        0x11 => Codec::AacLatm,
        0x1b => Codec::H264,
        0x24 => Codec::Hevc,
        0x81 => Codec::Ac3,
        0x87 => Codec::Eac3,
        // DVB carries these as private data and names them by descriptor.
        0x06 => descriptors.iter().find_map(|(tag, _)| match tag {
            0x6a => Some(Codec::Ac3),
            0x7a => Some(Codec::Eac3),
            0x59 => Some(Codec::DvbSubtitle),
            0x56 => Some(Codec::Teletext),
            _ => None,
        })?,
        _ => return None,
    })
}

/// Returns the timestamp and the offset of the payload.
fn parse_pes_header(d: &[u8]) -> Option<(Option<u64>, usize)> {
    if d.len() < 9 || d[..3] != [0, 0, 1] || d[6] & 0xc0 != 0x80 {
        return None;
    }
    let payload = 9 + usize::from(d[8]);
    if d.len() < payload {
        return None;
    }
    let pts = (d[7] & 0x80 != 0 && d[8] >= 5).then(|| {
        u64::from(d[9] >> 1 & 7) << 30
            | u64::from(d[10]) << 22
            | u64::from(d[11] >> 1) << 15
            | u64::from(d[12]) << 7
            | u64::from(d[13] >> 1)
    });
    Some((pts, payload))
}

/// CRC-32/MPEG-2. Yields zero over a section that includes its own checksum.
fn crc32(data: &[u8]) -> u32 {
    data.iter().fold(u32::MAX, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte) << 24, |c, _| {
            if c & 0x8000_0000 != 0 {
                c << 1 ^ 0x04c1_1db7
            } else {
                c << 1
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PMT_PID: u16 = 0x100;
    const VIDEO: u16 = 0x101;
    const AUDIO: u16 = 0x102;

    fn packet(pid: u16, start: bool, counter: u8, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() <= 184);
        let mut p = vec![SYNC, (pid >> 8) as u8 | u8::from(start) << 6, pid as u8];
        let stuffing = 184 - payload.len();
        if stuffing == 0 {
            p.push(0x10 | counter);
        } else {
            p.push(0x30 | counter);
            p.push(stuffing as u8 - 1);
            if stuffing > 1 {
                p.push(0);
                p.resize(4 + stuffing, 0xff);
            }
        }
        p.extend_from_slice(payload);
        assert_eq!(p.len(), PACKET);
        p
    }

    fn section(table: u8, body: &[u8]) -> Vec<u8> {
        let len = body.len() + 9;
        let mut s = vec![table, 0xb0 | (len >> 8) as u8, len as u8, 0, 1, 0xc1, 0, 0];
        s.extend_from_slice(body);
        let crc = crc32(&s);
        s.extend_from_slice(&crc.to_be_bytes());
        s
    }

    fn table(pid: u16, counter: u8, section: &[u8]) -> Vec<u8> {
        packet(pid, true, counter, &[&[0], section].concat())
    }

    fn tables() -> Vec<u8> {
        // Network table, a programme that is listed but absent, and ours.
        let pat = section(0, &[0, 0, 0xe0, 0x10, 0, 9, 0xe3, 0x00, 0, 1, 0xe1, 0x00]);
        let pmt = section(
            2,
            &[
                0xe1, 0x01, 0xf0, 0x00, // PCR PID, no programme descriptors
                0x1b, 0xe1, 0x01, 0xf0, 0x00, // H.264
                0x06, 0xe1, 0x02, 0xf0, 0x09, // private data, AC-3 by descriptor
                0x6a, 0x01, 0x00, 0x0a, 0x04, b'd', b'e', b'u', 0x00,
            ],
        );
        [table(0, 0, &pat), table(PMT_PID, 0, &pmt)].concat()
    }

    fn pes(pts: u64, bounded: bool, data: &[u8]) -> Vec<u8> {
        let len = if bounded { data.len() + 8 } else { 0 };
        let mut p = vec![0, 0, 1, 0xe0, (len >> 8) as u8, len as u8, 0x80, 0x80, 5];
        p.extend_from_slice(&[
            0x21 | (pts >> 29) as u8 & 0x0e,
            (pts >> 22) as u8,
            (pts >> 14) as u8 | 1,
            (pts >> 7) as u8,
            (pts << 1) as u8 | 1,
        ]);
        p.extend_from_slice(data);
        p
    }

    fn run(input: &[u8]) -> (Demuxer, Vec<Event>) {
        let mut demuxer = Demuxer::new();
        let mut events = Vec::new();
        demuxer.push(input, |e| events.push(e));
        demuxer.finish(|e| events.push(e));
        (demuxer, events)
    }

    fn units(events: &[Event]) -> Vec<&Pes> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::Pes(p) => Some(p),
                Event::Tracks(_) => None,
            })
            .collect()
    }

    #[test]
    fn announces_tracks_once() {
        let mut input = tables();
        let mut repeat = tables();
        repeat[3] += 1;
        repeat[PACKET + 3] += 1;
        input.extend(repeat);
        let (_, events) = run(&input);
        assert_eq!(
            events,
            [Event::Tracks(vec![
                Track {
                    pid: VIDEO,
                    codec: Codec::H264,
                    language: None,
                    services: Vec::new(),
                },
                Track {
                    pid: AUDIO,
                    codec: Codec::Ac3,
                    language: Some("deu".into()),
                    services: Vec::new(),
                },
            ])]
        );
    }

    #[test]
    fn joins_a_unit_split_over_packets_and_reads_its_timestamp() {
        let pts = 0x1_2345_6789;
        let unit = pes(pts, false, &[7; 300]);
        let input = [
            tables(),
            packet(VIDEO, true, 0, &unit[..184]),
            packet(VIDEO, false, 1, &unit[184..]),
        ]
        .concat();
        let (_, events) = run(&input);
        let units = units(&events);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].pts, Some(pts));
        assert_eq!(units[0].data, [7; 300]);
        assert!(!units[0].damaged);
    }

    #[test]
    fn delivers_bounded_units_without_waiting_for_the_next() {
        let mut demuxer = Demuxer::new();
        let mut events = Vec::new();
        let input = [tables(), packet(AUDIO, true, 0, &pes(9, true, &[1, 2, 3]))].concat();
        demuxer.push(&input, |e| events.push(e));
        assert_eq!(units(&events)[0].data, [1, 2, 3]);
    }

    #[test]
    fn output_does_not_depend_on_read_sizes() {
        let unit = pes(5, false, &[0x47; 300]);
        let input = [
            vec![1, 2, 0x47, 3], // joined mid-packet
            tables(),
            packet(VIDEO, true, 0, &unit[..184]),
            packet(VIDEO, false, 1, &unit[184..]),
        ]
        .concat();
        let (_, whole) = run(&input);
        assert_eq!(units(&whole).len(), 1);
        for size in [1, 7, 188, 189] {
            let mut demuxer = Demuxer::new();
            let mut events = Vec::new();
            for part in input.chunks(size) {
                demuxer.push(part, |e| events.push(e));
            }
            demuxer.finish(|e| events.push(e));
            assert_eq!(events, whole, "read size {size}");
        }
    }

    #[test]
    fn flags_units_with_lost_packets() {
        let unit = pes(5, false, &[7; 500]);
        let input = [
            tables(),
            packet(VIDEO, true, 0, &unit[..184]),
            packet(VIDEO, false, 2, &unit[368..]),
        ]
        .concat();
        let (_, events) = run(&input);
        assert!(units(&events)[0].damaged);
    }

    #[test]
    fn ignores_repeated_packets() {
        let unit = pes(5, false, &[7; 300]);
        let first = packet(VIDEO, true, 0, &unit[..184]);
        let input = [
            tables(),
            first.clone(),
            first,
            packet(VIDEO, false, 1, &unit[184..]),
        ]
        .concat();
        let (_, events) = run(&input);
        assert_eq!(units(&events).len(), 1);
        assert_eq!(units(&events)[0].data.len(), 300);
    }

    #[test]
    fn counts_encrypted_packets_and_drops_them() {
        let mut encrypted = packet(VIDEO, true, 0, &pes(5, false, &[7; 100]));
        encrypted[3] |= 0x80;
        let (demuxer, events) = run(&[tables(), encrypted].concat());
        assert_eq!(demuxer.scrambled_packets(), 1);
        assert!(units(&events).is_empty());
    }

    #[test]
    fn counts_units_that_are_encrypted_but_marked_clear() {
        let input = [tables(), packet(VIDEO, true, 0, &[0x5a; 184])].concat();
        let (demuxer, events) = run(&input);
        assert_eq!(demuxer.scrambled_packets(), 0);
        assert_eq!(demuxer.unreadable_units(), 1);
        assert!(units(&events).is_empty());
    }

    #[test]
    fn rejects_tables_with_a_bad_checksum() {
        let mut input = tables();
        let last = input.len() - 1;
        input[last] ^= 1;
        assert!(run(&input).1.is_empty());
    }

    #[test]
    fn survives_arbitrary_bytes() {
        // Small xorshift generator: deterministic, and no extra dependency.
        let mut x = 0x2545_f491_4f6c_dd1d_u64;
        for _ in 0..200 {
            let mut input = tables();
            for i in 0..PACKET * 20 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                input.push(match i % PACKET {
                    0 => SYNC,
                    1 => (x as u8 & 0x40) | 1,
                    2 => x as u8 & 3,
                    _ => x as u8,
                });
            }
            run(&input);
        }
    }

    #[test]
    fn lists_subtitles() {
        let teletext = b"fre\x09\x00fre\x10\x88fre\x28\x89";
        let pictures = b"DEU\x10\x00\x01\x00\x02deu\x24\x00\x03\x00\x03";
        let found: Vec<_> = subtitles(&[(0x56, teletext), (0x59, pictures), (0x59, b"xx")])
            .into_iter()
            .map(|s| (s.language, s.hard_of_hearing, s.page, s.shared_page))
            .collect();
        let fre = || "fre".to_owned();
        let deu = || "deu".to_owned();
        assert_eq!(
            found,
            [
                (fre(), false, 0x888, 0x888),
                (fre(), true, 0x889, 0x889),
                (deu(), false, 1, 2),
                (deu(), true, 3, 3),
            ]
        );
    }
}
