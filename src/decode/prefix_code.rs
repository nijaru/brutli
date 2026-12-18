use super::bit_reader::BitReader;

const MAX_CODE_BITS: usize = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PrefixCodeError {
    Empty,
    InvalidCodeLength,
    Incomplete,
    Oversubscribed,
}

const ROOT_BITS: usize = 9;

#[cfg(target_arch = "x86_64")]
const REVERSE8: [u8; 256] = {
    let mut table = [0_u8; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = (i as u8).reverse_bits();
        i += 1;
    }
    table
};

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn reverse_low_bits(value: u16, bits: u32) -> usize {
    let reversed = u16::from(REVERSE8[usize::from(value as u8)]) << 8
        | u16::from(REVERSE8[usize::from((value >> 8) as u8)]);
    usize::from(reversed >> (16 - bits))
}

#[derive(Debug, Clone)]
pub(super) enum PrefixCode {
    Single(u16),
    Table { mask: usize, entries: Box<[Entry]> },
}

/// Leaves store the symbol and total bit count. Branches store the offset
/// and mask of a secondary table, with bits == 0.
///
/// Other architectures benefit from one packed 32-bit lookup word; x86-64
/// gets better scheduling from directly loadable fields.
#[cfg(target_arch = "x86_64")]
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Entry {
    value: u16,
    bits: u8,
    mask: u8,
}

#[cfg(target_arch = "x86_64")]
impl Entry {
    #[inline(always)]
    const fn leaf(symbol: u16, bits: u8) -> Self {
        Self {
            value: symbol,
            bits,
            mask: 0,
        }
    }

    #[inline(always)]
    const fn branch(offset: u16, mask: u8) -> Self {
        Self {
            value: offset,
            bits: 0,
            mask,
        }
    }

    #[inline(always)]
    const fn value(self) -> u16 {
        self.value
    }

    #[inline(always)]
    const fn bits(self) -> u8 {
        self.bits & 0x0f
    }

    #[inline(always)]
    const fn second_bits(self) -> u8 {
        self.bits >> 4
    }

    #[inline(always)]
    const fn mask(self) -> u8 {
        self.mask
    }

    #[inline(always)]
    const fn raw(self) -> u32 {
        self.value as u32 | (self.bits as u32) << 16 | (self.mask as u32) << 24
    }

    #[inline(always)]
    fn tag_leaf(&mut self, mode: super::context::LiteralContextMode) {
        let length = self.bits;
        if length & 0x0f != 0 {
            let byte = self.value as u8;
            self.value = u16::from_le_bytes([byte, mode.previous_bits(byte)]);
            self.bits = (length & 0x0f) | (mode.second_bits(byte) << 4);
        }
    }
}

/// Low 16 bits hold the symbol or secondary offset, then the bit count and
/// secondary mask. Branches have bits == 0.
#[cfg(not(target_arch = "x86_64"))]
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Entry(u32);

#[cfg(not(target_arch = "x86_64"))]
impl Entry {
    #[inline(always)]
    const fn leaf(symbol: u16, bits: u8) -> Self {
        Self(symbol as u32 | (bits as u32) << 16)
    }

    #[inline(always)]
    const fn branch(offset: u16, mask: u8) -> Self {
        Self(offset as u32 | (mask as u32) << 24)
    }

    #[inline(always)]
    const fn value(self) -> u16 {
        self.0 as u16
    }

    #[inline(always)]
    const fn bits(self) -> u8 {
        ((self.0 >> 16) as u8) & 0x0f
    }

    #[inline(always)]
    const fn second_bits(self) -> u8 {
        ((self.0 >> 20) as u8) & 0x0f
    }

    #[inline(always)]
    const fn mask(self) -> u8 {
        (self.0 >> 24) as u8
    }

    #[inline(always)]
    const fn raw(self) -> u32 {
        self.0
    }

    #[inline(always)]
    fn tag_leaf(&mut self, mode: super::context::LiteralContextMode) {
        let length = self.bits();
        if length != 0 {
            let byte = self.value() as u8;
            self.0 = (self.0 & 0xff00_0000)
                | u32::from(byte)
                | u32::from(mode.previous_bits(byte)) << 8
                | u32::from(length | (mode.second_bits(byte) << 4)) << 16;
        }
    }
}

const _: () = assert!(size_of::<Entry>() == 4);

#[inline(always)]
fn fill_entries(table: &mut [Entry], start: usize, stride: usize, raw: u32) {
    let len = table.len();
    let mut index = start;
    while index < len {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: x86 Entry is repr(C) and exactly one u32. Vec entries may
        // only be 2-byte aligned, so the store is unaligned.
        unsafe {
            table
                .as_mut_ptr()
                .add(index)
                .cast::<u32>()
                .write_unaligned(raw);
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            table[index] = Entry(raw);
        }
        index += stride;
    }
}

#[derive(Clone, Copy)]
pub(super) struct TableRef<'a> {
    mask: usize,
    entries: &'a [Entry],
}

impl<'a> TableRef<'a> {
    #[inline(always)]
    pub(super) fn empty() -> Self {
        Self {
            mask: 0,
            entries: &[],
        }
    }

    #[inline(always)]
    pub(super) fn lookup_tagged(self, key: usize) -> (u16, u8, u8) {
        let root = key & self.mask;
        debug_assert!(root < self.entries.len());
        // SAFETY: tables are complete prefix codes; `from_symbols` fills
        // every reachable entry and `mask` covers the allocated root.
        let mut entry = unsafe { *self.entries.get_unchecked(root) };
        if entry.bits() == 0 {
            let index =
                usize::from(entry.value()) + ((key >> ROOT_BITS) & usize::from(entry.mask()));
            debug_assert!(index < self.entries.len());
            // SAFETY: branch offsets and masks address a secondary table
            // entirely inside the same allocation.
            entry = unsafe { *self.entries.get_unchecked(index) };
        }
        (entry.value(), entry.bits(), entry.second_bits())
    }
}

#[inline(always)]
pub(super) fn lookup_full(entries: &[Entry], key: usize) -> (u16, u8, u8) {
    let root = key & FULL_ROOT_MASK;
    debug_assert!(root < entries.len());
    let ptr = entries.as_ptr();
    // Entry is four bytes on every target: symbol/offset, bit count and
    // context tag in the high nibble, then the secondary mask.
    // SAFETY: the size assertion above guarantees the layout, `root` is within
    // the root table, and unaligned reads tolerate a 2-byte-aligned allocation.
    let mut raw = unsafe { ptr.add(root).cast::<u32>().read_unaligned() };
    let mut bits = (raw >> 16) as u8;
    if bits & 0x0f == 0 {
        let index = (raw & 0xffff) as usize + ((key >> ROOT_BITS) & ((raw >> 24) as usize));
        debug_assert!(index < entries.len());
        // SAFETY: the secondary table lies inside the same allocation.
        raw = unsafe { ptr.add(index).cast::<u32>().read_unaligned() };
        bits = (raw >> 16) as u8;
    }
    ((raw & 0xffff) as u16, bits & 0x0f, bits >> 4)
}

pub(super) const FULL_ROOT_MASK: usize = (1 << ROOT_BITS) - 1;

impl PrefixCode {
    #[inline(always)]
    pub(super) fn full_table(&self) -> Option<&[Entry]> {
        match self {
            Self::Table { mask, entries } if *mask == FULL_ROOT_MASK => Some(entries),
            _ => None,
        }
    }

    #[inline(always)]
    pub(super) fn table_ref(&self) -> Option<TableRef<'_>> {
        match self {
            Self::Single(_) => None,
            Self::Table { mask, entries } => Some(TableRef {
                mask: *mask,
                entries,
            }),
        }
    }

    /// Literal leaves need only eight symbol bits. Cache their contribution
    /// to the next context in the high byte, leaving branch offsets intact.
    pub(super) fn tag_literals(&mut self, mode: super::context::LiteralContextMode) {
        match self {
            Self::Single(symbol) => {
                let byte = *symbol as u8;
                *symbol = u16::from_le_bytes([byte, mode.previous_bits(byte)]);
            }
            Self::Table { entries, .. } => {
                for entry in entries {
                    entry.tag_leaf(mode);
                }
            }
        }
    }

    pub(super) fn single(symbol: u16) -> Self {
        Self::Single(symbol)
    }

    #[cfg(test)]
    pub(super) fn from_code_lengths(lengths: &[u8]) -> Result<Self, PrefixCodeError> {
        let symbols: Vec<_> = lengths
            .iter()
            .enumerate()
            .filter(|&(_, &n)| n != 0)
            .map(|(i, &n)| (i as u16, n))
            .collect();
        Self::from_symbols(&symbols)
    }

    /// Present (symbol, bit length) pairs in ascending symbol order. This
    /// order breaks ties between canonical codes of the same length.
    pub(super) fn from_symbols(symbols: &[(u16, u8)]) -> Result<Self, PrefixCodeError> {
        let mut counts = [0_usize; MAX_CODE_BITS + 1];
        for &(_, length) in symbols {
            *counts
                .get_mut(usize::from(length))
                .ok_or(PrefixCodeError::InvalidCodeLength)? += 1;
        }
        if counts[0] != 0 {
            return Err(PrefixCodeError::InvalidCodeLength);
        }
        match symbols {
            [] => return Err(PrefixCodeError::Empty),
            &[(symbol, _)] => return Ok(Self::Single(symbol)),
            _ => {}
        }

        // Assign canonical codes and verify that they fill exactly one tree
        // before allocating tables. Zero-length symbols occupy no code space.
        let mut first = [0_usize; MAX_CODE_BITS + 1];
        let mut end = 0;
        for bits in 1..=MAX_CODE_BITS {
            first[bits] = end << 1;
            end = first[bits] + counts[bits];
        }
        match end.cmp(&(1 << MAX_CODE_BITS)) {
            std::cmp::Ordering::Less => return Err(PrefixCodeError::Incomplete),
            std::cmp::Ordering::Greater => return Err(PrefixCodeError::Oversubscribed),
            std::cmp::Ordering::Equal => {}
        }

        let max = counts.iter().rposition(|&n| n != 0).unwrap();
        let root_size = 1 << max.min(ROOT_BITS);
        let mask = root_size - 1;
        let mut widths = [0_u8; 1 << ROOT_BITS];
        // The stream presents the first code bit in the low bit of a byte.
        // Each long-code prefix needs only its own longest suffix width.
        for bits in ROOT_BITS + 1..=max {
            for code in first[bits]..first[bits] + counts[bits] {
                let prefix = code >> (bits - ROOT_BITS);
                #[cfg(target_arch = "x86_64")]
                let reversed = {
                    let prefix = prefix as u16;
                    usize::from(REVERSE8[usize::from(prefix as u8)]) << 1 | usize::from(prefix >> 8)
                };
                #[cfg(not(target_arch = "x86_64"))]
                let reversed = prefix.reverse_bits() >> (usize::BITS - ROOT_BITS as u32);
                widths[reversed] = (bits - ROOT_BITS) as u8;
            }
        }
        let mut size = root_size;
        if max > ROOT_BITS {
            for width in widths.into_iter().filter(|&w| w != 0) {
                size += 1 << width;
            }
        }
        let mut entries = vec![Entry::default(); size];
        let mut offset = root_size;
        for &(symbol, bits) in symbols {
            let next = &mut first[usize::from(bits)];
            #[cfg(target_arch = "x86_64")]
            let key = reverse_low_bits(*next as u16, u32::from(bits));
            #[cfg(not(target_arch = "x86_64"))]
            let key = next.reverse_bits() >> (usize::BITS - u32::from(bits));
            *next += 1;
            let root = key & mask;
            let (table, start, stride) = if usize::from(bits) <= ROOT_BITS {
                (&mut entries[..root_size], key, 1 << bits)
            } else {
                let width = widths[root];
                let len = 1 << width;
                if entries[root].value() == 0 {
                    // At most 512 roots, each with a secondary table of at
                    // most 2^(15 - ROOT_BITS) entries. Offsets fit in u16.
                    debug_assert!(offset + len <= usize::from(u16::MAX));
                    entries[root] = Entry::branch(offset as u16, (len - 1) as u8);
                    offset += len;
                }
                let base = usize::from(entries[root].value());
                (
                    &mut entries[base..base + len],
                    key >> ROOT_BITS,
                    1 << (usize::from(bits) - ROOT_BITS),
                )
            };
            fill_entries(table, start, stride, Entry::leaf(symbol, bits).raw());
        }
        debug_assert_eq!(offset, size);
        Ok(Self::Table {
            mask,
            entries: entries.into_boxed_slice(),
        })
    }

    #[inline]
    pub(super) fn lookup(&self, key: usize) -> (u16, u8) {
        match self {
            Self::Single(symbol) => (*symbol, 0),
            Self::Table { mask, entries } => {
                let entries: &[Entry] = entries;
                let root = key & mask;
                debug_assert!(root < entries.len());
                // SAFETY: tables are complete prefix codes; every bit pattern
                // selects an entry written by `from_symbols`.
                let mut entry = unsafe { *entries.get_unchecked(root) };
                if entry.bits() == 0 {
                    let index = usize::from(entry.value())
                        + ((key >> ROOT_BITS) & usize::from(entry.mask()));
                    debug_assert!(index < entries.len());
                    // SAFETY: branch offsets and masks stay within the table.
                    entry = unsafe { *entries.get_unchecked(index) };
                }
                (entry.value(), entry.bits())
            }
        }
    }

    #[inline]
    pub(super) fn decode(
        &self,
        reader: &mut BitReader,
        input: &[u8],
        cursor: &mut usize,
    ) -> Option<u16> {
        if let Self::Single(symbol) = self {
            return Some(*symbol);
        }
        // Prefix freedom makes zero-padded lookahead valid whenever
        // the selected leaf's entire code is present.
        let (symbol, bits) = self.lookup(usize::from(reader.peek16(&input[*cursor..])));
        reader.read_bits(input, cursor, u32::from(bits))?;
        Some(symbol)
    }
}

#[cfg(test)]
mod tests {
    use super::{PrefixCode, PrefixCodeError};
    use crate::decode::bit_reader::BitReader;

    #[derive(Default)]
    struct Bits {
        bits: Vec<bool>,
    }

    impl Bits {
        fn push_prefix(&mut self, code: u16, length: u8) {
            for shift in (0..length).rev() {
                self.bits.push((code >> shift) & 1 != 0);
            }
        }

        fn into_bytes(self) -> Vec<u8> {
            let mut bytes = vec![0; self.bits.len().div_ceil(8)];
            for (index, bit) in self.bits.into_iter().enumerate() {
                if bit {
                    bytes[index / 8] |= 1 << (index % 8);
                }
            }
            bytes
        }
    }

    #[test]
    fn decodes_rfc_canonical_example() {
        let code = PrefixCode::from_code_lengths(&[3, 3, 3, 3, 3, 2, 4, 4]).unwrap();
        let expected_codes = [
            (5, 0b00, 2),
            (0, 0b010, 3),
            (1, 0b011, 3),
            (2, 0b100, 3),
            (3, 0b101, 3),
            (4, 0b110, 3),
            (6, 0b1110, 4),
            (7, 0b1111, 4),
        ];

        let mut bits = Bits::default();
        for &(_, encoded, length) in &expected_codes {
            bits.push_prefix(encoded, length);
        }
        let input = bits.into_bytes();

        let mut reader = BitReader::default();
        let mut cursor = 0;
        for &(expected, _, _) in &expected_codes {
            assert_eq!(
                code.decode(&mut reader, &input, &mut cursor),
                Some(expected)
            );
        }
    }

    #[test]
    fn single_symbol_consumes_no_bits() {
        let code = PrefixCode::single(42);
        let mut reader = BitReader::default();
        let mut cursor = 0;

        assert_eq!(code.decode(&mut reader, &[0xff], &mut cursor), Some(42));
        assert_eq!(cursor, 0);
    }

    #[test]
    fn resumes_symbol_across_input_slices() {
        let code = PrefixCode::from_code_lengths(&[1, 2, 3, 3]).unwrap();
        let mut bits = Bits::default();
        for _ in 0..3 {
            bits.push_prefix(0b111, 3);
        }
        let input = bits.into_bytes();

        let mut reader = BitReader::default();
        let mut first_cursor = 0;

        assert_eq!(
            code.decode(&mut reader, &input[..1], &mut first_cursor),
            Some(3)
        );
        assert_eq!(
            code.decode(&mut reader, &input[..1], &mut first_cursor),
            Some(3)
        );
        assert_eq!(
            code.decode(&mut reader, &input[..1], &mut first_cursor),
            None
        );
        assert_eq!(first_cursor, 1);

        let mut second_cursor = 0;
        assert_eq!(
            code.decode(&mut reader, &input[1..], &mut second_cursor),
            Some(3)
        );
    }

    #[test]
    fn long_codes_resume_at_every_alignment_without_claiming_trailing_bytes() {
        let code =
            PrefixCode::from_code_lengths(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 15])
                .unwrap();
        for padding in 0..8 {
            for symbol in 0..16_u16 {
                let length = (symbol + 1).min(15) as u8;
                let mut bits = Bits::default();
                bits.push_prefix(0, padding);
                bits.push_prefix((1 << length) - if symbol == 15 { 1 } else { 2 }, length);
                let mut data = bits.into_bytes();
                let end = data.len();
                data.extend([0xa5, 0xff]);
                for split in 1..=end {
                    let mut reader = BitReader::default();
                    let mut cursor = 0;
                    reader
                        .read_bits(&data, &mut cursor, padding.into())
                        .unwrap();
                    if split < end {
                        assert_eq!(code.decode(&mut reader, &data[..split], &mut cursor), None);
                        assert_eq!(cursor, split);
                    }
                    assert_eq!(code.decode(&mut reader, &data, &mut cursor), Some(symbol));
                    assert_eq!(cursor, end);
                    assert!(reader.align_to_byte_with_zero_fill());
                }
            }
        }
    }

    #[test]
    fn secondary_tables_cover_every_nine_bit_symbol() {
        let code = PrefixCode::from_code_lengths(&[9; 512]).unwrap();
        for symbol in 0..512 {
            let mut bits = Bits::default();
            bits.push_prefix(symbol, 9);
            let mut reader = BitReader::default();
            let mut cursor = 0;
            assert_eq!(
                code.decode(&mut reader, &bits.into_bytes(), &mut cursor),
                Some(symbol)
            );
            assert_eq!(cursor, 2);
        }
    }

    #[test]
    fn rejects_incomplete_tree() {
        assert_eq!(
            PrefixCode::from_code_lengths(&[2, 2]).unwrap_err(),
            PrefixCodeError::Incomplete
        );
    }

    #[test]
    fn rejects_oversubscribed_tree() {
        assert_eq!(
            PrefixCode::from_code_lengths(&[1, 1, 1]).unwrap_err(),
            PrefixCodeError::Oversubscribed
        );
    }

    #[test]
    fn sparse_codes_preserve_symbol_numbers_in_secondary_tables() {
        let mut symbols: Vec<_> = (0..9).map(|i| (i * 70, i as u8 + 1)).collect();
        symbols.push((703, 9));
        let code = PrefixCode::from_symbols(&symbols).unwrap();
        for (i, &(symbol, bits)) in symbols.iter().enumerate() {
            assert_eq!(code.lookup((1 << i) - 1), (symbol, bits));
        }
        assert_eq!(
            PrefixCode::from_symbols(&[(0, 0)]).unwrap_err(),
            PrefixCodeError::InvalidCodeLength
        );
    }

    #[test]
    fn rejects_too_long_code() {
        assert_eq!(
            PrefixCode::from_code_lengths(&[1, 16]).unwrap_err(),
            PrefixCodeError::InvalidCodeLength
        );
    }
}
