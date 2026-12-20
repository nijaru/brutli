/// Incremental least-significant-bit-first reader for the Brotli bitstream.
///
/// Only bits from consumed bytes survive a call. The command loop can
/// temporarily stage whole words but must return unused lookahead.
#[derive(Debug, Default)]
pub(super) struct BitReader {
    buffer: u64,
    buffered: u32,
}

// Keep long insert runs in the command-local reader. The input budget below
// reserves the worst-case prefix width for every literal, so larger values
// also reserve more tail bytes for the slower staged fallback. 96 keeps
// typical encoded hash and integrity strings inside the command loop.
pub(super) const MAX_BULK_LITERALS: usize = 96;

// One insert/copy code and two extras, literals, then distance and extra.
// Before each refill, bytes advanced * 8 is less than bits consumed plus
// bits requested. Leave a whole word past that bound for the final load.
const COMMAND_BITS: usize = 15 + 48 + MAX_BULK_LITERALS * 15 + 15 + 24;
pub(super) const BULK_INPUT: usize = COMMAND_BITS.div_ceil(8) + 8;

/// Command-local lookahead. Only the low `bits` belong to the reservoir;
/// the high bits may overlap the start of `tail` until we hand back control.
pub(super) struct BulkReader<'a> {
    word: u64,
    bits: u32,
    tail: &'a [u8],
}

impl<'a> BulkReader<'a> {
    pub(super) fn new(reader: &BitReader, tail: &'a [u8]) -> Self {
        Self {
            word: reader.buffer,
            bits: reader.buffered,
            tail,
        }
    }

    // Reserve the final word for lookahead and budget two bytes for each
    // literal (the longest prefix is 15 bits).
    pub(super) fn literal_capacity(input_len: usize) -> usize {
        input_len.saturating_sub(8) / 2
    }

    #[inline(always)]
    pub(super) fn table_symbol(&mut self, table: super::prefix_code::FullTable<'_>) -> (u16, u8) {
        if self.bits < 15 {
            self.refill();
        }
        let (symbol, n, second) = table.lookup(self.word as usize);
        self.word >>= n;
        self.bits -= u32::from(n);
        (symbol, second)
    }

    #[inline(never)]
    pub(super) fn decode_quads(
        &mut self,
        table: super::prefix_code::FullTable<'_>,
        width: u8,
        dst: &mut [u8],
    ) {
        let count = 4 * u32::from(width);
        let (chunks, rest) = dst.as_chunks_mut::<4>();
        for chunk in chunks {
            if self.bits < count {
                self.refill();
            }
            if let Some(bytes) = table.literal_quad(self.word, width) {
                *chunk = bytes;
                self.bits -= count;
                self.word >>= count;
            } else {
                for byte in chunk {
                    *byte = self.table_symbol(table).0 as u8;
                }
            }
        }
        for byte in rest {
            *byte = self.table_symbol(table).0 as u8;
        }
    }

    pub(super) fn has_command(&self) -> bool {
        self.tail.len() >= BULK_INPUT
    }

    /// Restore the incremental reader and return the unadvanced input length.
    pub(super) fn finish(self, reader: &mut BitReader) -> usize {
        reader.buffer = self.word & ((1u64 << self.bits) - 1);
        reader.buffered = self.bits;
        self.tail.len()
    }

    #[inline(always)]
    fn refill(&mut self) {
        let next = u64::from_le_bytes(*self.tail.first_chunk().unwrap());
        // Advance whole bytes to leave 56..=63 valid bits. Any overlap
        // from the last load is ORed with the same immutable input bits.
        let bytes = (63 - self.bits) / 8;
        self.tail = &self.tail[bytes as usize..];
        self.word |= next << self.bits;
        self.bits += bytes * 8;
    }

    #[inline(always)]
    pub(super) fn symbol(&mut self, tree: &super::prefix_code::PrefixCode) -> u16 {
        if self.bits < 15 {
            self.refill();
        }
        let (symbol, n) = tree.lookup(self.word as usize);
        self.word >>= n;
        self.bits -= u32::from(n);
        symbol
    }

    #[inline(always)]
    pub(super) fn symbol_tree(&mut self, tree: super::prefix_code::BulkTree<'_>) -> u16 {
        use super::prefix_code::BulkTree;
        match tree {
            BulkTree::Single(symbol) => symbol,
            BulkTree::Table(root) => self.table_symbol(root).0,
        }
    }

    #[inline(always)]
    pub(super) fn extra(&mut self, n: u32) -> u64 {
        debug_assert!(n <= 48);
        if self.bits < n {
            self.refill();
        }
        let value = self.word & ((1u64 << n) - 1);
        self.word >>= n;
        self.bits -= n;
        value
    }
}

impl BitReader {
    /// Keep enough headroom that refilling by one byte can never overflow the
    /// 64-bit staging buffer.
    const MAX_READ_BITS: u32 = 56;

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
    use super::{BULK_INPUT, BitReader, BulkReader, MAX_BULK_LITERALS};
    use crate::decode::prefix_code::PrefixCode;

    #[test]
    fn bulk_command_budget_covers_maximum_widths_at_every_alignment() {
        // All ones selects the last 15-bit leaf. Exercise the input budget
        // even with widths that need not occur together in a valid command.
        let tree =
            PrefixCode::from_code_lengths(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 15])
                .unwrap();
        let input = [0xff; BULK_INPUT];
        for buffered in 0..64 {
            let mut reader = BitReader {
                buffer: (1_u64 << buffered) - 1,
                buffered,
            };
            let mut bulk = BulkReader::new(&reader, &input);
            assert!(bulk.has_command());
            assert_eq!(bulk.symbol(&tree), 15);
            assert_eq!(bulk.extra(48), (1 << 48) - 1);
            for _ in 0..MAX_BULK_LITERALS {
                assert_eq!(bulk.symbol(&tree), 15);
            }
            assert_eq!(bulk.symbol(&tree), 15);
            assert_eq!(bulk.extra(24), (1 << 24) - 1);
            let mut cursor = input.len() - bulk.finish(&mut reader);
            reader.return_lookahead(0, &mut cursor);
            assert_eq!(
                buffered as usize + cursor * 8 - reader.buffered as usize,
                super::COMMAND_BITS
            );
        }
    }

    #[test]
    fn returning_lookahead_keeps_partial_byte_and_prior_input() {
        let mut reader = BitReader::default();
        let mut cursor = 0;
        assert_eq!(reader.read_bits(&[0xab], &mut cursor, 12), None);

        let input = [0, 0xcd, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde];
        let mut cursor = 1;
        let mut bits = BulkReader::new(&reader, &input[cursor..]);
        assert_eq!(bits.extra(12), 0xdab);
        cursor = input.len() - bits.finish(&mut reader);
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
