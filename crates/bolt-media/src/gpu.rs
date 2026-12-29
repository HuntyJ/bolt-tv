//! Video decoding by hardware made for it: through Vulkan Video on computers,
//! and through MediaCodec on Android.
//!
//! Nothing here is certain to work: there may be no such hardware, or it may
//! not take this stream. Callers have to be ready to decode on the processor
//! instead.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::ts::Codec;
use crate::video::Samples;

#[cfg(target_os = "android")]
#[path = "gpu/android.rs"]
mod platform;
#[cfg(not(target_os = "android"))]
#[path = "gpu/vulkan.rs"]
mod platform;

static ALLOWED: AtomicBool = AtomicBool::new(true);

/// Whether to use the graphics card where possible, from the next channel on.
pub fn allow(allowed: bool) {
    ALLOWED.store(allowed, Ordering::SeqCst);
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

/// Decodes one stream.
pub(crate) trait Card: Send {
    /// Takes one access unit of a stream whose pictures have this width and
    /// height, and returns the pictures that are ready, in display order.
    fn decode(
        &mut self,
        data: &[u8],
        pts: Option<i64>,
        size: (u32, u32),
        out: &mut Vec<Picture>,
    ) -> Result<(), GivenUp>;
    /// Returns the pictures still held back. Nothing can be decoded after this.
    fn finish(&mut self, out: &mut Vec<Picture>);
    /// Pieces of the stream that could not be decoded.
    fn errors(&self) -> u64;
}

/// Returns `None` where only the processor can decode this.
pub(crate) fn open(codec: Codec, size: (u32, u32)) -> Option<Box<dyn Card>> {
    if !ALLOWED.load(Ordering::SeqCst) {
        return None;
    }
    platform::open(codec, size)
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
    #[cfg_attr(target_os = "android", expect(dead_code))]
    fn failed(&self) -> Result<(), GivenUp> {
        if self.working { Ok(()) } else { Err(GivenUp) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
