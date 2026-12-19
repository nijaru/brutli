use super::bit_reader::{BitReader, BulkReader};

const SHORT_CODE_COUNT: u16 = 16;
const SHORT_INDEX_BITS: u64 = 0x1111110000003210;
const SHORT_DELTA_BITS: u64 = 0x3d2e1f3d2e1f0000;
const MAX_DISTANCE_BITS: u16 = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DistanceError {
    InvalidSymbol,
    InvalidShortDistance,
}

#[derive(Debug, Clone)]
pub(super) struct RecentDistances {
    values: [usize; 4],
}

impl Default for RecentDistances {
    fn default() -> Self {
        Self {
            values: [4, 11, 15, 16],
        }
    }
}

impl RecentDistances {
    pub(super) fn last(&self) -> usize {
        self.values[0]
    }

    pub(super) fn push(&mut self, distance: usize) {
        self.values.copy_within(..3, 1);
        self.values[0] = distance;
    }

    #[inline(always)]
    fn resolve_short(&self, symbol: u16) -> Result<usize, DistanceError> {
        debug_assert!(symbol < SHORT_CODE_COUNT);
        let shift = usize::from(symbol) * 4;
        let index = ((SHORT_INDEX_BITS >> shift) & 0x0f) as usize & 3;
        let delta = (((SHORT_DELTA_BITS >> shift) as i8) << 4 >> 4) as isize;
        let distance = self.values[index] as isize + delta;
        if distance <= 0 {
            return Err(DistanceError::InvalidShortDistance);
        }
        Ok(distance as usize)
    }

    /// The caller retains the symbol if the extra bits are incomplete.
    #[inline]
    pub(super) fn decode(
        &self,
        symbol: u16,
        postfix_bits: u8,
        direct_codes: u16,
        reader: &mut BitReader,
        input: &[u8],
        cursor: &mut usize,
    ) -> Result<Option<usize>, DistanceError> {
        self.decode_with(symbol, postfix_bits, direct_codes, |n| {
            reader.read_bits(input, cursor, n)
        })
    }

    #[inline(always)]
    pub(super) fn decode_with(
        &self,
        symbol: u16,
        postfix_bits: u8,
        direct_codes: u16,
        read: impl FnOnce(u32) -> Option<u64>,
    ) -> Result<Option<usize>, DistanceError> {
        if symbol < SHORT_CODE_COUNT {
            return self.resolve_short(symbol).map(Some);
        }
        let raw = symbol - SHORT_CODE_COUNT;
        // With the default distance alphabet, no low bits need to be
        // separated and the decoded range starts at distance one.
        if postfix_bits == 0 && direct_codes == 0 {
            return Self::read_distance(raw, 0, 0, read);
        }
        if raw < direct_codes {
            return Ok(Some(usize::from(raw) + 1));
        }
        Self::read_distance(raw - direct_codes, postfix_bits, direct_codes, read)
    }

    #[inline(always)]
    pub(super) fn decode_bulk(
        &self,
        symbol: u16,
        postfix_bits: u8,
        direct_codes: u16,
        bits: &mut BulkReader<'_>,
    ) -> Result<usize, DistanceError> {
        if symbol < SHORT_CODE_COUNT {
            return self.resolve_short(symbol);
        }
        let raw = symbol - SHORT_CODE_COUNT;
        let (code, direct, postfix) = if postfix_bits == 0 && direct_codes == 0 {
            (raw, 0, 0)
        } else if raw < direct_codes {
            return Ok(usize::from(raw) + 1);
        } else {
            (raw - direct_codes, direct_codes, postfix_bits)
        };
        let high = code >> postfix;
        let width = 1 + (high >> 1);
        if width > MAX_DISTANCE_BITS {
            return Err(DistanceError::InvalidSymbol);
        }
        let extra = bits.extra(u32::from(width));
        let low = code & ((1 << postfix) - 1);
        let offset = ((2 + usize::from(high & 1)) << width) - 4;
        Ok(((offset + extra as usize) << postfix) + usize::from(low) + usize::from(direct) + 1)
    }

    #[inline(always)]
    fn read_distance(
        code: u16,
        postfix_bits: u8,
        direct_codes: u16,
        read: impl FnOnce(u32) -> Option<u64>,
    ) -> Result<Option<usize>, DistanceError> {
        let high = code >> postfix_bits;
        let bits = 1 + (high >> 1);
        // Each extra-bit width has two prefixes per postfix value.
        if bits > MAX_DISTANCE_BITS {
            return Err(DistanceError::InvalidSymbol);
        }
        let Some(extra) = read(u32::from(bits)) else {
            return Ok(None);
        };
        let low = code & ((1 << postfix_bits) - 1);
        let offset = ((2 + usize::from(high & 1)) << bits) - 4;
        Ok(Some(
            ((offset + extra as usize) << postfix_bits)
                + usize::from(low)
                + usize::from(direct_codes)
                + 1,
        ))
    }
}

pub(super) fn distance_alphabet_size(
    distance_postfix_bits: u8,
    num_direct_distance_codes: u16,
) -> u16 {
    debug_assert!(distance_postfix_bits <= 3);
    debug_assert!(num_direct_distance_codes <= 120);
    SHORT_CODE_COUNT
        + num_direct_distance_codes
        + (MAX_DISTANCE_BITS << (distance_postfix_bits + 1))
}

#[cfg(test)]
mod tests {
    use super::{DistanceError, RecentDistances, distance_alphabet_size};
    use crate::decode::bit_reader::BitReader;

    #[test]
    fn initial_recent_distances_match_the_spec() {
        let recent = RecentDistances::default();
        let expected = [4, 11, 15, 16, 3, 5, 2, 6, 1, 7, 10, 12, 9, 13, 8, 14];

        for (symbol, &distance) in expected.iter().enumerate() {
            assert_eq!(recent.resolve_short(symbol as u16), Ok(distance));
        }
    }

    #[test]
    fn rejects_non_positive_short_distance() {
        let mut recent = RecentDistances::default();
        recent.push(1);
        assert_eq!(
            recent.resolve_short(4),
            Err(DistanceError::InvalidShortDistance)
        );
    }

    #[test]
    fn pushes_recent_distances_newest_first() {
        let mut recent = RecentDistances::default();
        recent.push(23);
        recent.push(42);

        assert_eq!(recent.resolve_short(0), Ok(42));
        assert_eq!(recent.resolve_short(1), Ok(23));
        assert_eq!(recent.resolve_short(2), Ok(4));
        assert_eq!(recent.resolve_short(3), Ok(11));
    }

    #[test]
    fn decodes_direct_distances_without_extra_bits() {
        let recent = RecentDistances::default();
        let mut reader = BitReader::default();
        let mut cursor = 0;

        for (symbol, expected) in [(16, 1), (17, 2), (18, 3), (19, 4)] {
            assert_eq!(
                recent.decode(symbol, 0, 4, &mut reader, &[], &mut cursor),
                Ok(Some(expected))
            );
        }
    }

    #[test]
    fn decodes_postfix_distance_extra_bits() {
        let recent = RecentDistances::default();
        let mut reader = BitReader::default();
        assert_eq!(recent.decode(28, 2, 12, &mut reader, &[], &mut 0), Ok(None));
        assert_eq!(
            recent.decode(28, 2, 12, &mut reader, &[1], &mut 0),
            Ok(Some(17))
        );
    }

    #[test]
    fn resumes_extra_bits_across_input_slices() {
        let recent = RecentDistances::default();
        let mut reader = BitReader::default();
        let mut cursor = 0;
        // Symbol 32 needs nine extra bits; the next field starts in byte two.
        assert_eq!(
            recent.decode(32, 0, 0, &mut reader, &[0xaa], &mut cursor),
            Ok(None)
        );
        assert_eq!(cursor, 1);
        cursor = 0;
        assert_eq!(
            recent.decode(32, 0, 0, &mut reader, &[0x55], &mut cursor),
            Ok(Some(1021 + 0x1aa))
        );
        assert_eq!(cursor, 1);
        assert_eq!(reader.read_bits(&[], &mut 0, 7), Some(0x2a));
    }

    #[test]
    fn accepts_exactly_the_declared_distance_alphabet() {
        let recent = RecentDistances::default();
        for postfix in 0..=3 {
            for direct in (0..16).map(|n| n << postfix) {
                let end = distance_alphabet_size(postfix, direct);
                for symbol in 16..end {
                    let distance = recent
                        .decode_with(symbol, postfix, direct, |bits| {
                            assert!((1..=24).contains(&bits));
                            Some((1 << bits) - 1)
                        })
                        .unwrap()
                        .unwrap();
                    assert!(distance > 0);
                }
                for symbol in [end, u16::MAX] {
                    assert_eq!(
                        recent.decode_with(symbol, postfix, direct, |_| panic!("invalid prefix")),
                        Err(DistanceError::InvalidSymbol)
                    );
                }
            }
        }
    }
}
