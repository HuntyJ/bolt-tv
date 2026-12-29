//! Reads the picture shape from H.264 sequence headers, which the decoder
//! does not report.

/// Width over height of a picture, given its size and that of one sample.
///
/// Standard definition signals shapes slightly off 4:3 and 16:9, because only
/// 702 of its 720 columns count. Receivers show those as exactly 4:3 and 16:9.
pub fn aspect((width, height): (u32, u32), (across, down): (u32, u32)) -> Option<f32> {
    let small = height <= 576;
    if across == 0 || down == 0 || width == 0 || height == 0 || (small && across == down) {
        // No standard-definition format has square samples, so that is a mistake.
        return None;
    }
    let aspect = (width as f32 * across as f32) / (height as f32 * down as f32);
    let common = [4.0 / 3.0, 16.0 / 9.0];
    let exact = common.into_iter().find(|c| (aspect / c - 1.0).abs() < 0.04);
    Some(exact.unwrap_or(aspect))
}

/// The sample shape in an H.264 sequence parameter set, given without its
/// header byte and emulation prevention. `None` if absent or malformed.
pub fn h264_sample(sps: &[u8]) -> Option<(u32, u32)> {
    let mut r = Bits { data: sps, at: 0 };
    let profile = r.bits(8)?;
    r.bits(16)?; // Constraints and level.
    r.ue()?;
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma = r.ue()?;
        if chroma == 3 {
            r.bits(1)?;
        }
        r.ue()?; // Bit depths.
        r.ue()?;
        r.bits(1)?;
        if r.flag()? {
            for list in 0..if chroma == 3 { 12 } else { 8 } {
                if r.flag()? {
                    r.skip_scaling_list(if list < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    r.ue()?;
    match r.ue()? {
        0 => {
            r.ue()?;
        }
        1 => {
            r.bits(1)?;
            r.ue()?;
            r.ue()?;
            for _ in 0..r.ue()?.min(255) {
                r.ue()?;
            }
        }
        _ => {}
    }
    r.ue()?;
    r.bits(1)?;
    r.ue()?; // Width and height.
    r.ue()?;
    if !r.flag()? {
        r.bits(1)?;
    }
    r.bits(1)?;
    if r.flag()? {
        for _ in 0..4 {
            r.ue()?; // Cropping.
        }
    }
    if !r.flag()? || !r.flag()? {
        return None;
    }
    r.sample_shape()?
}

pub(crate) struct Bits<'a> {
    pub data: &'a [u8],
    pub at: usize,
}

impl Bits<'_> {
    pub fn bits(&mut self, count: usize) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            let byte = self.data.get(self.at / 8)?;
            value = value << 1 | u32::from(byte >> (7 - self.at % 8) & 1);
            self.at += 1;
        }
        Some(value)
    }

    pub fn flag(&mut self) -> Option<bool> {
        Some(self.bits(1)? != 0)
    }

    /// The shape of one sample, as H.264 and H.265 both write it. The inner value
    /// is `None` if unspecified.
    pub fn sample_shape(&mut self) -> Option<Option<(u32, u32)>> {
        const COMMON: [(u32, u32); 16] = [
            (1, 1),
            (12, 11),
            (10, 11),
            (16, 11),
            (40, 33),
            (24, 11),
            (20, 11),
            (32, 11),
            (80, 33),
            (18, 11),
            (15, 11),
            (64, 33),
            (160, 99),
            (4, 3),
            (3, 2),
            (2, 1),
        ];
        Some(match self.bits(8)? {
            255 => Some((self.bits(16)?, self.bits(16)?)),
            index => (index as usize)
                .checked_sub(1)
                .and_then(|i| COMMON.get(i).copied()),
        })
    }

    pub fn skip(&mut self, count: usize) -> Option<()> {
        self.at += count;
        (self.at <= self.data.len() * 8).then_some(())
    }

    /// An unsigned Exp-Golomb number.
    pub fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
        }
        // Longer numbers do not occur in valid headers.
        (zeros < 32).then_some(())?;
        Some((1 << zeros) - 1 + self.bits(zeros)?)
    }

    fn skip_scaling_list(&mut self, size: usize) -> Option<()> {
        let (mut last, mut next) = (8i64, 8i64);
        for _ in 0..size {
            if next != 0 {
                let code = i64::from(self.ue()?);
                let delta = if code % 2 == 1 {
                    (code + 1) / 2
                } else {
                    -code / 2
                };
                next = (last + delta).rem_euclid(256);
            }
            if next != 0 {
                last = next;
            }
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_broadcast_shapes() {
        const FULL: (u32, u32) = (720, 576);
        assert_eq!(aspect(FULL, (12, 11)), Some(4.0 / 3.0));
        assert_eq!(aspect(FULL, (16, 15)), Some(4.0 / 3.0));
        assert_eq!(aspect(FULL, (16, 11)), Some(16.0 / 9.0));
        assert_eq!(aspect((544, 576), (32, 17)), Some(16.0 / 9.0));
        assert_eq!(aspect((1440, 1080), (4, 3)), Some(16.0 / 9.0));
        assert_eq!(aspect((1920, 800), (1, 1)), Some(2.4));
        // Shapes that make no sense are left for the caller to decide.
        assert_eq!(aspect(FULL, (1, 1)), None);
        assert_eq!(aspect(FULL, (0, 1)), None);
    }

    #[test]
    fn reads_the_sample_shape() {
        // Baseline profile, 720x576 progressive, sample shape 2 (12:11).
        let mut bits = String::from("01000010 00000000 00011110");
        // Identifier, frame number length, order count type and length.
        bits += "1 1 1 1";
        // References, gaps, 45 by 36 macroblocks, frames only, inference.
        bits += "010 0 00000101101 00000100100 1 1";
        // No cropping, then extra information with a sample shape.
        bits += "0 1 1 00000010";
        let mut bits: Vec<u8> = bits.bytes().filter(|b| *b != b' ').collect();
        bits.resize(bits.len().next_multiple_of(8), b'0');
        let sps: Vec<u8> = bits
            .chunks(8)
            .map(|c| c.iter().fold(0, |v, b| v << 1 | (b - b'0')))
            .collect();
        assert_eq!(h264_sample(&sps), Some((12, 11)));
        for cut in 0..sps.len() - 1 {
            assert_eq!(h264_sample(&sps[..cut]), None);
        }
        assert_eq!(h264_sample(&[0; 64]), None);
    }
}
