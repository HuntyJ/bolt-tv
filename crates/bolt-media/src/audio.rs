//! Audio decoding for broadcast codecs. Output is always stereo.

use oxideav_core::{CodecId, CodecParameters, Decoder, Error, Packet, SampleFormat, TimeBase};
use rusty_aac::{AacDecoder, latm::LatmDecoder};
use symphonia::core::codecs::audio::{
    AudioCodecParameters, AudioDecoder as _, AudioDecoderOptions, well_known::CODEC_ID_MP2,
};
use symphonia::core::packet::PacketRef;
use symphonia::core::units::{Duration, Timestamp};
use symphonia::default::codecs::MpaDecoder;

use crate::ts::Codec;

/// Enough for any supported frame; more means the stream lost sync.
const MAX_BUFFER: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Pcm {
    pub rate: u32,
    /// Interleaved left and right.
    pub samples: Vec<f32>,
    /// 90 kHz ticks.
    pub pts: Option<i64>,
}

impl Pcm {
    /// Length in 90 kHz ticks.
    pub fn duration(&self) -> i64 {
        self.samples.len() as i64 / 2 * 90_000 / i64::from(self.rate.max(1))
    }
}

enum Backend {
    Mp2(Box<MpaDecoder>),
    Adts(Box<AacDecoder>),
    Latm(Box<LatmDecoder>),
    Ac3(Box<dyn Decoder>),
}

pub struct AudioDecoder {
    backend: Backend,
    buf: Vec<u8>,
    /// Timestamp taking effect for the first frame at or after this offset.
    mark: Option<(usize, i64)>,
    clock: Option<i64>,
    errors: u64,
}

impl AudioDecoder {
    /// Returns `None` when `codec` is not a supported audio codec.
    pub fn new(codec: Codec) -> Option<Self> {
        let backend = match codec {
            Codec::Mp2 => {
                let mut params = AudioCodecParameters::new();
                params.for_codec(CODEC_ID_MP2);
                Backend::Mp2(Box::new(
                    MpaDecoder::try_new(&params, &AudioDecoderOptions::default()).ok()?,
                ))
            }
            Codec::AacAdts => Backend::Adts(Box::default()),
            Codec::AacLatm => Backend::Latm(Box::default()),
            Codec::Ac3 | Codec::Eac3 => {
                // This decoder takes both kinds.
                let id = CodecId::new(oxideav_ac3::CODEC_ID_STR_EAC3);
                let mut params = CodecParameters::audio(id);
                params.sample_format = Some(SampleFormat::F32);
                Backend::Ac3(oxideav_ac3::decoder::make_eac3_decoder(&params).ok()?)
            }
            _ => return None,
        };
        Some(Self {
            backend,
            buf: Vec::new(),
            mark: None,
            clock: None,
            errors: 0,
        })
    }

    /// Frames that could not be decoded.
    pub fn errors(&self) -> u64 {
        self.errors
    }

    /// Decodes every complete frame. Frames may span calls.
    pub fn decode(&mut self, data: &[u8], pts: Option<i64>, out: &mut Vec<Pcm>) {
        if self.buf.len() > MAX_BUFFER {
            self.buf.clear();
            self.mark = None;
        }
        if let Some(pts) = pts {
            self.mark = Some((self.buf.len(), pts));
        }
        self.buf.extend_from_slice(data);

        let mut pos = 0;
        while pos < self.buf.len() {
            let rest = &self.buf[pos..];
            let len = match self.backend.frame_len(rest) {
                Framing::Length(len) => len,
                Framing::NeedMore => break,
                Framing::Invalid => {
                    pos += 1;
                    continue;
                }
            };
            if rest.len() < len {
                break;
            }
            if let Some((at, pts)) = self.mark
                && pos >= at
            {
                self.clock = Some(pts);
                self.mark = None;
            }
            match self.backend.decode(&rest[..len]) {
                Some((rate, channels, samples)) if !samples.is_empty() => {
                    let pcm = Pcm {
                        rate,
                        samples: to_stereo(&samples, channels),
                        pts: self.clock,
                    };
                    self.clock = self.clock.map(|c| c + pcm.duration());
                    out.push(pcm);
                }
                // Nothing to play, such as an extra E-AC-3 substream.
                Some(_) => {}
                None => self.errors += 1,
            }
            pos += len;
        }
        self.buf.drain(..pos);
        if let Some((at, _)) = &mut self.mark {
            *at = at.saturating_sub(pos);
        }
    }
}

enum Framing {
    Length(usize),
    NeedMore,
    Invalid,
}

impl Backend {
    /// Size of the frame starting at `d`, which is not empty.
    fn frame_len(&self, d: &[u8]) -> Framing {
        let sync = match self {
            Self::Mp2(_) | Self::Adts(_) => 0xff,
            Self::Latm(_) => 0x56,
            Self::Ac3(_) => 0x0b,
        };
        if d[0] != sync {
            return Framing::Invalid;
        }
        if d.len() < 8 {
            return Framing::NeedMore;
        }
        let len = match self {
            Self::Mp2(_) => mp2_frame_len(d),
            Self::Adts(_) => rusty_aac::parse_adts(d).ok().map(|h| h.frame_length),
            Self::Latm(_) => rusty_aac::latm::is_loas(d)
                .then(|| 3 + (usize::from(d[1] & 0x1f) << 8 | usize::from(d[2]))),
            Self::Ac3(_) => ac3_header(d).map(|h| h.bytes),
        };
        match len {
            Some(len) if len > 0 => Framing::Length(len),
            _ => Framing::Invalid,
        }
    }

    /// Returns the sample rate, channel count and interleaved samples.
    fn decode(&mut self, frame: &[u8]) -> Option<(u32, usize, Vec<f32>)> {
        match self {
            Self::Mp2(decoder) => {
                let packet = PacketRef::new(0, Timestamp::ZERO, Duration::ZERO, frame);
                let buffer = decoder.decode_ref(&packet).ok()?;
                let mut samples = Vec::new();
                buffer.copy_to_vec_interleaved(&mut samples);
                let spec = buffer.spec();
                Some((spec.rate(), spec.channels().count(), samples))
            }
            Self::Adts(decoder) => {
                let audio = decoder.decode(frame, None).ok()?;
                Some((audio.sample_rate, audio.channels.into(), audio.samples))
            }
            Self::Latm(decoder) => {
                let (audio, _) = decoder.decode(frame, None).ok()?;
                Some((audio.sample_rate, audio.channels.into(), audio.samples))
            }
            Self::Ac3(decoder) => {
                let header = ac3_header(frame)?;
                if header.extra {
                    return Some((header.rate, 2, Vec::new()));
                }
                let packet = Packet::new(0, TimeBase::new(1, 90_000), frame.to_vec());
                decoder.send_packet(&packet).ok()?;
                let (mut channels, mut samples) = (2, Vec::new());
                loop {
                    match decoder.receive_frame() {
                        Ok(oxideav_core::Frame::Audio(audio)) => {
                            let data = audio.data.first()?;
                            channels = data.len() / 4 / audio.samples.max(1) as usize;
                            let (values, _) = data.as_chunks::<4>();
                            samples.extend(values.iter().map(|v| f32::from_le_bytes(*v)));
                        }
                        Ok(_) | Err(Error::NeedMore) => break,
                        Err(_) => return None,
                    }
                }
                Some((header.rate, channels, samples))
            }
        }
    }
}

struct Ac3Header {
    bytes: usize,
    rate: u32,
    /// Adds channels to another frame, or belongs to another programme.
    extra: bool,
}

/// Reads the start of an AC-3 or E-AC-3 frame.
fn ac3_header(d: &[u8]) -> Option<Ac3Header> {
    const RATES: [u32; 3] = [48_000, 44_100, 32_000];
    const KBPS: [usize; 19] = [
        32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640,
    ];
    if d.len() < 6 || d[..2] != [0x0b, 0x77] {
        return None;
    }
    let rate = RATES.get(usize::from(d[4] >> 6)).copied();
    match d[5] >> 3 {
        version @ 0..=10 => {
            let rate = rate?;
            let size = usize::from(d[4] & 0x3f);
            let kbps = KBPS.get(size / 2)?;
            // A frame holds 1536 samples, and its size is in 16-bit words.
            let mut words = kbps * 96_000 / rate as usize;
            if rate == 44_100 {
                words += size % 2;
            }
            Some(Ac3Header {
                bytes: words * 2,
                rate: rate >> version.saturating_sub(8),
                extra: false,
            })
        }
        11..=16 => Some(Ac3Header {
            bytes: ((usize::from(d[2] & 7) << 8 | usize::from(d[3])) + 1) * 2,
            // Low rates are half of the usual ones.
            rate: match rate {
                Some(rate) => rate,
                None => RATES.get(usize::from(d[4] >> 4 & 3))? / 2,
            },
            extra: d[2] >> 6 == 1 || d[2] >> 3 & 7 != 0,
        }),
        _ => None,
    }
}

fn mp2_frame_len(d: &[u8]) -> Option<usize> {
    const MPEG1: [usize; 14] = [
        32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
    ];
    const MPEG2: [usize; 14] = [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    // Sync word, then layer II.
    if d[0] != 0xff || d[1] & 0xe6 != 0xe4 {
        return None;
    }
    let (rates, divisor) = match d[1] >> 3 & 3 {
        3 => (MPEG1, 1),
        2 => (MPEG2, 2),
        _ => return None,
    };
    let kbps = rates.get(usize::from(d[2] >> 4).checked_sub(1)?)?;
    let hz = [44_100, 48_000, 32_000].get(usize::from(d[2] >> 2 & 3))? / divisor;
    Some(144_000 * kbps / hz + usize::from(d[2] >> 1 & 1))
}

/// Mixes interleaved samples in WAV channel order down to two channels.
fn to_stereo(samples: &[f32], channels: usize) -> Vec<f32> {
    const HALF_POWER: f32 = std::f32::consts::FRAC_1_SQRT_2;
    // Leaves headroom for the added channels without making dialogue too quiet.
    const GAIN: f32 = 0.7;
    match channels {
        0 => Vec::new(),
        1 => samples.iter().flat_map(|s| [*s, *s]).collect(),
        2 => samples.to_vec(),
        _ => samples
            .chunks_exact(channels)
            .flat_map(|c| {
                let (centre, back) = match channels {
                    3 => (c[2], [0.0; 2]),
                    4 => (0.0, [c[2], c[3]]),
                    5 => (c[2], [c[3], c[4]]),
                    // Channel 3 is the subwoofer, which stereo mixes leave out.
                    _ => (c[2], [c[4], c[5]]),
                };
                [0, 1].map(|side| {
                    (GAIN * (c[side] + HALF_POWER * (centre + back[side]))).clamp(-1.0, 1.0)
                })
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty 192 kbps, 48 kHz stereo frame: valid, and decodes to silence.
    fn silence() -> Vec<u8> {
        let mut frame = vec![0; 576];
        frame[..4].copy_from_slice(&[0xff, 0xfd, 0xa4, 0x00]);
        frame
    }

    #[test]
    fn knows_mp2_frame_sizes() {
        assert_eq!(mp2_frame_len(&silence()), Some(576));
        assert_eq!(mp2_frame_len(&[0xff, 0xfb, 0xa4, 0]), None); // layer III
        assert_eq!(mp2_frame_len(&[0xff, 0xfd, 0xf4, 0]), None); // bad bit rate
    }

    #[test]
    fn timestamps_follow_frames_across_calls() {
        let two = [silence(), silence()].concat();
        let mut decoder = AudioDecoder::new(Codec::Mp2).unwrap();
        let mut out = Vec::new();
        decoder.decode(&two[..900], Some(1000), &mut out);
        decoder.decode(&two[900..], None, &mut out);
        // The second timestamp belongs to the frame starting in that call.
        decoder.decode(&silence(), Some(9000), &mut out);
        let pts: Vec<_> = out.iter().map(|p| p.pts).collect();
        assert_eq!(pts, [Some(1000), Some(1000 + 2160), Some(9000)]);
        assert!(out.iter().all(|p| p.rate == 48_000 && p.duration() == 2160));
        assert_eq!(decoder.errors(), 0);
    }

    #[test]
    fn finds_the_next_frame_after_rubbish() {
        let mut decoder = AudioDecoder::new(Codec::Mp2).unwrap();
        let mut out = Vec::new();
        let input = [vec![0xff, 1, 2, 0xff, 0xff], silence()].concat();
        decoder.decode(&input, Some(5), &mut out);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn reads_ac3_headers() {
        let read = |d: [u8; 6]| ac3_header(&d).map(|h| (h.bytes, h.rate, h.extra));
        // As sent by Sky (AC-3) and Canal+ (E-AC-3).
        assert_eq!(
            read([0x0b, 0x77, 0, 0, 0x1c, 0x30]),
            Some((1536, 48_000, false))
        );
        assert_eq!(
            read([0x0b, 0x77, 0, 0xff, 0x30, 0x80]),
            Some((512, 48_000, false))
        );
        // 44.1 kHz frames alternate between two sizes.
        assert_eq!(
            read([0x0b, 0x77, 0, 0, 0x54, 0x40]),
            Some((834, 44_100, false))
        );
        assert_eq!(
            read([0x0b, 0x77, 0, 0, 0x55, 0x40]),
            Some((836, 44_100, false))
        );
        // Extra channels.
        assert_eq!(
            read([0x0b, 0x77, 0x40, 0xff, 0x30, 0x80]),
            Some((512, 48_000, true))
        );
        assert_eq!(read([0x0b, 0x77, 0, 0, 0xc0, 0x30]), None);
        assert_eq!(read([0x0b, 0x77, 0, 0, 0x3f, 0x30]), None);
    }

    #[test]
    fn mixes_down_to_stereo() {
        assert_eq!(to_stereo(&[0.5, 0.25], 1), [0.5, 0.5, 0.25, 0.25]);
        assert_eq!(to_stereo(&[0.5, 0.25], 2), [0.5, 0.25]);
        // The centre is heard equally on both sides, the subwoofer on neither.
        let centre = to_stereo(&[0.0, 0.0, 0.5, 0.0, 0.0, 0.0], 6);
        assert!(centre[0] > 0.0 && centre[0] == centre[1]);
        assert_eq!(to_stereo(&[0.0, 0.0, 0.0, 1.0, 0.0, 0.0], 6), [0.0, 0.0]);
        assert_eq!(to_stereo(&[1.0; 6], 6), [1.0, 1.0]);
    }

    #[test]
    fn rejects_codecs_that_are_not_audio() {
        assert!(AudioDecoder::new(Codec::H264).is_none());
    }
}
