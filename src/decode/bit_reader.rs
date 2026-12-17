/// Incremental least-significant-bit-first reader for the Brotli bitstream.
///
/// Only bits from consumed bytes survive a call. The command loop can
/// temporarily stage whole words but must return unused lookahead.
#[derive(Debug, Default)]
pub(super) struct BitReader {
    buffer: u64,
    buffered: u32,
}

impl BitReader {
    /// Keep enough headroom that refilling by one byte can never overflow the
    /// 64-bit staging buffer.
    const MAX_READ_BITS: u32 = 56;

    /// Refill once for several symbols. A Brotli code is at most 15 bits,
    /// so appending 32 bits when below that threshold always fits.
    #[inline(always)]
    pub(super) fn read_body_symbol(
        &mut self,
        input: &[u8],
        cursor: &mut usize,
        lookup: impl FnOnce(usize) -> (u16, u8),
    ) -> Option<u16> {
        if self.buffered < 15 {
            let tail = &input[*cursor..];
            let Some(word) = tail.first_chunk() else {
                let (symbol, bits) = lookup(usize::from(self.peek16(tail)));
                self.read_bits(input, cursor, u32::from(bits))?;
                return Some(symbol);
            };
            self.buffer |= u64::from(u32::from_le_bytes(*word)) << self.buffered;
            self.buffered += 32;
            *cursor += 4;
        }
        let (symbol, bits) = lookup(self.buffer as usize);
        debug_assert!(bits <= 15);
        self.buffer >>= bits;
        self.buffered -= u32::from(bits);
        Some(symbol)
    }

    /// Never rewind past this call's slice: earlier calls may have staged
    /// part of a field that cannot be returned to the current caller.
    pub(super) fn return_lookahead(&mut self, start: usize, cursor: &mut usize) {
        let bytes = (*cursor - start).min((self.buffered / 8) as usize);
        *cursor -= bytes;
        self.buffered -= bytes as u32 * 8;
        self.buffer &= (1_u64 << self.buffered) - 1;
    }

    /// Look ahead without claiming bytes that might follow the stream.
    /// Missing high bits are zero; the caller must consume the actual code
    /// with `read_bits` to verify it is present.
    #[inline]
    pub(super) fn peek16(&self, input: &[u8]) -> u16 {
        let next = match input {
            [lo, hi, ..] => u16::from_le_bytes([*lo, *hi]),
            [lo] => u16::from(*lo),
            [] => 0,
        };
        (self.buffer | (u64::from(next) << self.buffered)) as u16
    }

    /// Reads `count` bits in Brotli's least-significant-bit-first order.
    ///
    /// `cursor` is advanced for each input byte transferred into the internal
    /// staging buffer. If the input ends before `count` bits are available,
    /// the consumed bytes remain buffered and `None` is returned.
    #[inline]
    pub(super) fn read_bits(
        &mut self,
        input: &[u8],
        cursor: &mut usize,
        count: u32,
    ) -> Option<u64> {
        assert!(count <= Self::MAX_READ_BITS);

        while self.buffered < count {
            let byte = *input.get(*cursor)?;
            self.buffer |= u64::from(byte) << self.buffered;
            self.buffered += 8;
            *cursor += 1;
        }

        let mask = if count == 0 { 0 } else { (1_u64 << count) - 1 };
        let value = self.buffer & mask;
        self.buffer >>= count;
        self.buffered -= count;
        Some(value)
    }

    /// Consumes the remainder of the current byte and reports whether every
    /// discarded fill bit was zero.
    ///
    /// If the reader is not byte-aligned, those bits have already been pulled
    /// into the staging buffer with the current byte, so alignment never needs
    /// additional input.
    pub(super) fn align_to_byte_with_zero_fill(&mut self) -> bool {
        let count = self.buffered % 8;
        if count == 0 {
            return true;
        }

        let mask = (1_u64 << count) - 1;
        let is_zero = self.buffer & mask == 0;
        self.buffer >>= count;
        self.buffered -= count;
        is_zero
    }

    #[cfg(test)]
    fn buffered_bits(&self) -> u32 {
        self.buffered
    }
}

#[cfg(test)]
mod tests {
    use super::BitReader;

    #[test]
    fn returning_lookahead_keeps_partial_byte_and_prior_input() {
        let mut reader = BitReader::default();
        let mut cursor = 0;
        assert_eq!(reader.read_bits(&[0xab], &mut cursor, 12), None);

        let input = [0, 0xcd, 0x12, 0x34, 0x56];
        let mut cursor = 1;
        let symbol = reader.read_body_symbol(&input, &mut cursor, |key| ((key & 0xfff) as u16, 12));
        assert_eq!(symbol, Some(0xdab));
        assert_eq!(cursor, input.len());
        reader.return_lookahead(1, &mut cursor);
        assert_eq!(cursor, 2);
        assert_eq!(reader.read_bits(&input, &mut cursor, 4), Some(0xc));
        assert_eq!(reader.read_bits(&input, &mut cursor, 8), Some(0x12));
    }

    #[test]
    fn reads_lsb_first() {
        let mut reader = BitReader::default();
        let input = [0b1011_0010];
        let mut cursor = 0;

        assert_eq!(reader.read_bits(&input, &mut cursor, 3), Some(0b010));
        assert_eq!(reader.read_bits(&input, &mut cursor, 3), Some(0b110));
        assert_eq!(reader.read_bits(&input, &mut cursor, 2), Some(0b10));
        assert_eq!(cursor, 1);
        assert_eq!(reader.buffered_bits(), 0);
    }

    #[test]
    fn reads_across_byte_boundaries() {
        let mut reader = BitReader::default();
        let input = [0b1111_0000, 0b0000_1111];
        let mut cursor = 0;

        assert_eq!(reader.read_bits(&input, &mut cursor, 12), Some(0x0ff0));
        assert_eq!(cursor, 2);
        assert_eq!(reader.buffered_bits(), 4);
    }

    #[test]
    fn retains_partial_input_across_calls() {
        let mut reader = BitReader::default();
        let mut first_cursor = 0;

        assert_eq!(reader.read_bits(&[0xaa], &mut first_cursor, 12), None);
        assert_eq!(first_cursor, 1);
        assert_eq!(reader.buffered_bits(), 8);

        let mut second_cursor = 0;
        assert_eq!(
            reader.read_bits(&[0x0f], &mut second_cursor, 12),
            Some(0x0faa)
        );
        assert_eq!(second_cursor, 1);
        assert_eq!(reader.buffered_bits(), 4);
    }

    #[test]
    fn zero_bit_read_does_not_consume_input() {
        let mut reader = BitReader::default();
        let mut cursor = 0;

        assert_eq!(reader.read_bits(&[0xff], &mut cursor, 0), Some(0));
        assert_eq!(cursor, 0);
    }

    #[test]
    fn byte_alignment_validates_fill_bits() {
        let mut reader = BitReader::default();
        let mut cursor = 0;

        assert_eq!(reader.read_bits(&[0b0000_0101], &mut cursor, 3), Some(5));
        assert!(reader.align_to_byte_with_zero_fill());
        assert_eq!(reader.buffered_bits(), 0);

        let mut cursor = 0;
        assert_eq!(reader.read_bits(&[0b1000_0101], &mut cursor, 3), Some(5));
        assert!(!reader.align_to_byte_with_zero_fill());
        assert_eq!(reader.buffered_bits(), 0);
    }
}
