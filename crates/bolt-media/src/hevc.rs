//! Reads the parts of H.265 headers that the decoder does not report: colours,
//! picture shape, and how interlaced pictures were sent.

use crate::shape::Bits;

/// What a sequence parameter set says about showing its pictures.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sequence {
    /// Width and height of a picture.
    pub size: (u32, u32),
    /// Width over height of one sample.
    pub sample: Option<(u32, u32)>,
    /// Code points for the transfer curve and the colour matrix.
    pub colour: Option<(u32, u32)>,
    /// Each picture is a single field.
    pub fields: bool,
    /// Timing messages say which field or fields a picture holds.
    field_info: bool,
}

/// Reads a sequence parameter set, given without its header bytes and emulation
/// prevention.
pub fn sequence(sps: &[u8]) -> Option<Sequence> {
    let mut r = Bits { data: sps, at: 0 };
    r.bits(4)?;
    let layers = r.bits(3)? as usize + 1;
    r.bits(1)?;
    skip_profile(&mut r, layers)?;
    r.ue()?;
    if r.ue()? == 3 {
        r.bits(1)?;
    }
    let mut size = (r.ue()?, r.ue()?);
    if r.flag()? {
        // Counted in colour samples, of which 4:2:0 has half as many.
        let (left, right, top, bottom) = (r.ue()?, r.ue()?, r.ue()?, r.ue()?);
        let cut = |length: u32, a: u32, b: u32| {
            length.saturating_sub(a.saturating_add(b).saturating_mul(2))
        };
        size = (cut(size.0, left, right), cut(size.1, top, bottom));
    }
    r.ue()?; // Bit depths.
    r.ue()?;
    let order_bits = r.ue()?.min(12) as usize + 4;
    let ordering = if r.flag()? { layers } else { 1 };
    for _ in 0..ordering * 3 + 6 {
        r.ue()?; // Buffering for each layer, then six block sizes and depths.
    }
    if r.flag()? && r.flag()? {
        skip_scaling_lists(&mut r)?;
    }
    r.bits(2)?;
    if r.flag()? {
        r.bits(8)?; // Uncompressed blocks.
        r.ue()?;
        r.ue()?;
        r.bits(1)?;
    }
    skip_reference_sets(&mut r)?;
    if r.flag()? {
        for _ in 0..r.ue()?.min(32) {
            r.bits(order_bits + 1)?; // Long-term references.
        }
    }
    r.bits(2)?;
    let mut sequence = Sequence {
        size,
        ..Sequence::default()
    };
    if !r.flag()? {
        return Some(sequence);
    }
    if r.flag()? {
        sequence.sample = r.sample_shape()?;
    }
    if r.flag()? {
        r.bits(1)?;
    }
    if r.flag()? {
        r.bits(4)?;
        if r.flag()? {
            r.bits(8)?;
            sequence.colour = Some((r.bits(8)?, r.bits(8)?));
        }
    }
    if r.flag()? {
        r.ue()?; // Position of the colour samples.
        r.ue()?;
    }
    r.bits(1)?;
    sequence.fields = r.flag()?;
    sequence.field_info = r.flag()?;
    Some(sequence)
}

fn skip_profile(r: &mut Bits, layers: usize) -> Option<()> {
    r.skip(88 + 8)?;
    if layers > 1 {
        let present = r.bits(16)?;
        for layer in 0..layers - 1 {
            let flags = present >> (14 - 2 * layer);
            r.skip(if flags & 2 != 0 { 88 } else { 0 })?;
            r.skip(if flags & 1 != 0 { 8 } else { 0 })?;
        }
    }
    Some(())
}

fn skip_scaling_lists(r: &mut Bits) -> Option<()> {
    for size in 0..4 {
        for _ in 0..if size == 3 { 2 } else { 6 } {
            if r.flag()? {
                let start = usize::from(size > 1);
                for _ in 0..start + (16 << (2 * size)).min(64) {
                    r.ue()?;
                }
            } else {
                r.ue()?;
            }
        }
    }
    Some(())
}

/// Reads past the short-term reference picture sets. A set can be coded as a
/// change to the one before, so the distances have to be worked out.
fn skip_reference_sets(r: &mut Bits) -> Option<()> {
    let mut last: Vec<i64> = Vec::new();
    for set in 0..r.ue()?.min(64) {
        if set > 0 && r.flag()? {
            let back = r.flag()?;
            let step = i64::from(r.ue()?) + 1;
            let step = if back { -step } else { step };
            let mut next = Vec::new();
            for distance in last.iter().copied().chain([0]) {
                let used = r.flag()? || r.flag()?;
                if used && distance + step != 0 {
                    next.push(distance + step);
                }
            }
            // Nearest first: earlier pictures, then later ones.
            next.sort_by_key(|d| (*d > 0, d.abs()));
            last = next;
        } else {
            let (before, after) = (r.ue()?.min(16), r.ue()?.min(16));
            last.clear();
            for (count, sign) in [(before, -1), (after, 1)] {
                let mut distance = 0;
                for _ in 0..count {
                    distance += sign * (i64::from(r.ue()?) + 1);
                    r.bits(1)?;
                    last.push(distance);
                }
            }
        }
    }
    Some(())
}

/// What the messages accompanying a picture say about it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Messages {
    /// For pictures that hold one field: it is the lower one.
    pub lower: Option<bool>,
    /// Decoding may begin here, even without a key picture.
    pub recovery: bool,
    /// The transfer curve preferred over the one in the sequence header.
    pub transfer: Option<u32>,
}

impl Messages {
    /// Reads a message unit, given without its header bytes and emulation
    /// prevention.
    pub fn read(&mut self, unit: &[u8], sequence: &Sequence) {
        // The last byte only marks the end.
        let mut rest = unit;
        while rest.len() > 2 {
            let Some((kind, after)) = number(rest) else {
                return;
            };
            let Some((size, after)) = number(after) else {
                return;
            };
            let Some((payload, after)) = after.split_at_checked(size) else {
                return;
            };
            rest = after;
            match kind {
                1 if sequence.field_info => {
                    self.lower = match payload.first().map(|b| b >> 4) {
                        Some(1 | 9 | 11) => Some(false),
                        Some(2 | 10 | 12) => Some(true),
                        _ => None,
                    };
                }
                6 => self.recovery = true,
                147 => self.transfer = payload.first().map(|b| u32::from(*b)),
                _ => {}
            }
        }
    }
}

/// A number stored as a run of 255s and a final byte.
fn number(data: &[u8]) -> Option<(usize, &[u8])> {
    let full = data.iter().take_while(|b| **b == 255).count();
    let last = data.get(full)?;
    Some((full * 255 + usize::from(*last), &data[full + 1..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_messages() {
        let sequence = Sequence {
            field_info: true,
            ..Sequence::default()
        };
        let read = |unit: &[u8]| {
            let mut m = Messages::default();
            m.read(unit, &sequence);
            m
        };
        // Timing with the lower field, then a recovery point.
        let both = read(&[1, 1, 0x20, 6, 1, 0b0010_0100, 0x80]);
        assert_eq!((both.lower, both.recovery), (Some(true), true));
        assert_eq!(read(&[1, 1, 0x10, 0x80]).lower, Some(false));
        assert_eq!(read(&[1, 1, 0x00, 0x80]).lower, None);
        assert_eq!(read(&[147, 1, 18, 0x80]).transfer, Some(18));
        // Cut short.
        assert_eq!(read(&[1, 9, 0x20, 0x80]), Messages::default());
        assert_eq!(read(&[255, 255, 255]), Messages::default());
    }

    #[test]
    fn rejects_headers_that_are_cut_short() {
        for length in 0..40 {
            assert_eq!(sequence(&vec![0; length]), None);
        }
    }
}
