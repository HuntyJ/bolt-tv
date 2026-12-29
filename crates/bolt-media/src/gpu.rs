//! H.265 decoding on the graphics card, through Vulkan Video.
//!
//! Nothing here is certain to work: the computer may have no Vulkan, its
//! graphics card no video decoder, and that decoder may not take this stream.
//! Callers have to be ready to decode on the processor instead.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use pixelforge::decoder::{DecodeConfig, DecodedFrame, Decoder, FramePoll};
use pixelforge::encoder::{BitDepth, ChromaFormat};
use pixelforge::{Codec, DownloadedFrame, PixelForgeError};
use pixelforge::{VideoContext, VideoContextBuilder, YuvDownloader};

use crate::video::Samples;

static ALLOWED: AtomicBool = AtomicBool::new(true);

/// Whether to use the graphics card where possible, from the next channel on.
pub fn allow(allowed: bool) {
    ALLOWED.store(allowed, Ordering::SeqCst);
}

/// Opening the graphics card takes a tenth of a second, so it stays open
/// between channels.
static CARD: Mutex<Card> = Mutex::new(Card::Untried);

enum Card {
    Untried,
    Open(VideoContext),
    Missing,
}

fn card() -> Option<VideoContext> {
    let mut card = CARD.lock().unwrap_or_else(PoisonError::into_inner);
    if let Card::Untried = *card {
        let opened = VideoContextBuilder::new()
            .app_name("Bolt TV")
            .require_decode(Codec::H265)
            .build();
        *card = match opened {
            Ok(context) => Card::Open(context),
            Err(e) => {
                eprintln!("no H.265 decoding on the graphics card: {e}");
                Card::Missing
            }
        };
    }
    match &*card {
        Card::Open(context) => Some(context.clone()),
        _ => None,
    }
}

/// Makes the next channel open the graphics card again.
fn forget_card() {
    let mut card = CARD.lock().unwrap_or_else(PoisonError::into_inner);
    if let Card::Open(_) = *card {
        *card = Card::Untried;
    }
}

/// A decoded picture in ordinary memory.
pub(crate) struct Picture {
    pub width: u32,
    pub height: u32,
    pub planes: [Samples; 3],
    pub bit_depth: u8,
    pub pts: Option<i64>,
}

/// The graphics card cannot go on with this stream.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct GivenUp;

pub(crate) struct Hevc {
    decoder: Decoder,
    downloader: YuvDownloader,
    trouble: Trouble,
    errors: u64,
}

impl Hevc {
    /// How long to wait for the last pictures of a stream.
    const LAST: Duration = Duration::from_secs(1);
    /// Stands for a missing timestamp, as the decoder carries a plain number.
    const NONE: u64 = u64::MAX;

    pub fn open() -> Option<Self> {
        if !ALLOWED.load(Ordering::SeqCst) {
            return None;
        }
        let card = card()?;
        let opened = Decoder::new(card.clone(), DecodeConfig::new(Codec::H265))
            .and_then(|decoder| Ok((decoder, YuvDownloader::new(&card)?)));
        match opened {
            Ok((decoder, downloader)) => Some(Self {
                decoder,
                downloader,
                trouble: Trouble::default(),
                errors: 0,
            }),
            Err(e) => {
                eprintln!("could not start decoding on the graphics card: {e}");
                forget_card();
                None
            }
        }
    }

    /// Pieces of the stream that could not be decoded.
    pub fn errors(&self) -> u64 {
        self.errors
    }

    /// Takes one access unit, and returns the pictures that are ready, in
    /// display order.
    pub fn decode(
        &mut self,
        data: &[u8],
        pts: Option<i64>,
        out: &mut Vec<Picture>,
    ) -> Result<(), GivenUp> {
        let time = pts.map_or(Self::NONE, i64::cast_unsigned);
        self.trouble.unit()?;
        if let Err(e) = self.decoder.decode(data, time) {
            self.failed(&e)?;
        }
        while self.take(out)? == Taken::Picture {}
        Ok(())
    }

    /// Returns the pictures still held back. Nothing can be decoded after this.
    pub fn finish(&mut self, out: &mut Vec<Picture>) {
        if self.decoder.finish().is_err() {
            return;
        }
        let started = Instant::now();
        while started.elapsed() < Self::LAST {
            match self.take(out) {
                Ok(Taken::Picture) => {}
                Ok(Taken::Nothing) => std::thread::sleep(Duration::from_millis(1)),
                Ok(Taken::End) | Err(GivenUp) => return,
            }
        }
    }

    fn take(&mut self, out: &mut Vec<Picture>) -> Result<Taken, GivenUp> {
        let copied = match self.decoder.try_next_frame() {
            Ok(FramePoll::Frame(frame)) => self.copy(&frame),
            Ok(FramePoll::Pending) => return Ok(Taken::Nothing),
            Ok(FramePoll::Finished) => return Ok(Taken::End),
            Err(e) => Err(e),
        };
        match copied {
            Ok(picture) => {
                out.push(picture);
                self.trouble.showed();
            }
            Err(e) => self.failed(&e)?,
        }
        Ok(Taken::Picture)
    }

    fn copy(&mut self, frame: &DecodedFrame) -> Result<Picture, PixelForgeError> {
        if frame.chroma_format() != ChromaFormat::Yuv420 {
            return Err(PixelForgeError::NoSuitableDevice(
                "only 4:2:0 pictures can be shown".into(),
            ));
        }
        let (planes, bit_depth) = planes(self.downloader.download(frame)?);
        Ok(Picture {
            width: frame.width(),
            height: frame.height(),
            planes,
            bit_depth,
            pts: Some(frame.pts())
                .filter(|pts| *pts != Self::NONE)
                .map(u64::cast_signed),
        })
    }

    fn failed(&mut self, error: &PixelForgeError) -> Result<(), GivenUp> {
        self.errors += 1;
        // Only damaged data gets another chance.
        let result = if matches!(error, PixelForgeError::InvalidInput(_)) {
            self.trouble.failed()
        } else {
            Err(GivenUp)
        };
        if result.is_err() {
            eprintln!("decoding on the graphics card failed: {error}");
            if matches!(error, PixelForgeError::DeviceLost) {
                forget_card();
            }
        }
        result
    }
}

#[derive(PartialEq, Eq)]
enum Taken {
    Picture,
    Nothing,
    End,
}

/// Decides when bad reception must be something worse.
#[derive(Default)]
struct Trouble {
    /// Whether any picture came out yet.
    working: bool,
    /// Units since the last picture.
    waiting: u32,
}

impl Trouble {
    /// About two seconds. Channels send key pictures at least that often.
    const LIMIT: u32 = 100;

    fn showed(&mut self) {
        (self.working, self.waiting) = (true, 0);
    }

    fn unit(&mut self) -> Result<(), GivenUp> {
        self.waiting += 1;
        if self.waiting > Self::LIMIT {
            return Err(GivenUp);
        }
        Ok(())
    }

    /// An error on the way to the first picture means that the stream does not
    /// suit the graphics card.
    fn failed(&self) -> Result<(), GivenUp> {
        if self.working { Ok(()) } else { Err(GivenUp) }
    }
}

/// Separates the interleaved colour samples, and moves 10-bit samples from the
/// top of each word to the bottom.
fn planes(copy: DownloadedFrame) -> ([Samples; 3], u8) {
    match copy.bit_depth {
        BitDepth::Eight => {
            let uv = copy.uv.as_chunks().0;
            let u = uv.iter().map(|[u, _]| *u).collect();
            let v = uv.iter().map(|[_, v]| *v).collect();
            ([copy.y, u, v].map(Samples::Bytes), 8)
        }
        BitDepth::Ten => {
            let word = |low, high| u16::from_le_bytes([low, high]) >> 6;
            let y = copy.y.as_chunks().0;
            let y = y.iter().map(|[l, h]| word(*l, *h)).collect();
            let uv = copy.uv.as_chunks().0;
            let u = uv.iter().map(|[l, h, _, _]| word(*l, *h)).collect();
            let v = uv.iter().map(|[_, _, l, h]| word(*l, *h)).collect();
            ([y, u, v].map(Samples::Words), 10)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy(bit_depth: BitDepth, y: &[u8], uv: &[u8]) -> DownloadedFrame {
        DownloadedFrame {
            y: y.to_vec(),
            uv: uv.to_vec(),
            width: 2,
            height: 2,
            chroma_format: ChromaFormat::Yuv420,
            bit_depth,
        }
    }

    #[test]
    fn separates_the_planes() {
        let (planes, depth) = planes(copy(BitDepth::Eight, &[1, 2, 3, 4], &[5, 6]));
        assert_eq!(depth, 8);
        assert_eq!(
            planes,
            [vec![1, 2, 3, 4], vec![5], vec![6]].map(Samples::Bytes)
        );
    }

    #[test]
    fn moves_ten_bit_samples_down() {
        let bytes = |samples: &[u16]| -> Vec<u8> {
            samples
                .iter()
                .flat_map(|s| (s << 6).to_le_bytes())
                .collect()
        };
        let (y, uv) = (bytes(&[0, 64, 940, 1023]), bytes(&[512, 700]));
        let (planes, depth) = planes(copy(BitDepth::Ten, &y, &uv));
        assert_eq!(depth, 10);
        assert_eq!(
            planes,
            [vec![0, 64, 940, 1023], vec![512], vec![700]].map(Samples::Words)
        );
    }

    #[test]
    fn gives_up_at_once_when_nothing_ever_worked() {
        assert_eq!(Trouble::default().failed(), Err(GivenUp));
    }

    #[test]
    fn puts_up_with_bad_reception_for_a_while() {
        let mut trouble = Trouble::default();
        trouble.showed();
        for _ in 0..3 {
            for _ in 0..Trouble::LIMIT {
                assert_eq!(trouble.unit(), Ok(()));
                assert_eq!(trouble.failed(), Ok(()));
            }
            trouble.showed();
        }
        for _ in 0..Trouble::LIMIT {
            assert_eq!(trouble.unit(), Ok(()));
        }
        assert_eq!(trouble.unit(), Err(GivenUp));
    }
}
