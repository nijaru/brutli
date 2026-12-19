use super::bit_writer::BitWriter;

const INSERT_BASE: [usize; 24] = [
    0, 1, 2, 3, 4, 5, 6, 8, 10, 14, 18, 26, 34, 50, 66, 98, 130, 194, 322, 578, 1090, 2114, 6210,
    22594,
];
const INSERT_EXTRA_BITS: [u8; 24] = [
    0, 0, 0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 7, 8, 9, 10, 12, 14, 24,
];
const COPY_BASE: [usize; 24] = [
    2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 14, 18, 22, 30, 38, 54, 70, 102, 134, 198, 326, 582, 1094, 2118,
];
const COPY_EXTRA_BITS: [u8; 24] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 7, 8, 9, 10, 24,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LengthCode {
    code: u8,
    extra: u32,
    extra_bits: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct InsertCommand {
    pub(super) symbol: u16,
    insert_extra: u32,
    copy_extra: u32,
    insert_bits: u8,
    copy_bits: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ExplicitCommand {
    pub(super) symbol: u16,
    insert_extra: u32,
    copy_extra: u32,
    insert_bits: u8,
    copy_bits: u8,
}

impl InsertCommand {
    #[inline(always)]
    pub(super) fn for_length(length: usize) -> Self {
        let insert = INSERT.encode(length);
        let copy = COPY.encode(4);
        let symbol = combine_length_codes(insert.code, copy.code, false);
        Self {
            symbol,
            insert_extra: insert.extra,
            copy_extra: copy.extra,
            insert_bits: insert.extra_bits,
            copy_bits: copy.extra_bits,
        }
    }

    pub(super) const fn extra_bit_count(self) -> u8 {
        self.insert_bits + self.copy_bits
    }

    pub(super) fn packed_extra(self) -> (u64, u8) {
        let bits = self.insert_bits + self.copy_bits;
        debug_assert!(bits <= 48);
        let extra = u64::from(self.insert_extra) | (u64::from(self.copy_extra) << self.insert_bits);
        (extra, bits)
    }

    pub(super) fn write_extra(self, writer: &mut BitWriter) {
        let (extra, bits) = self.packed_extra();
        writer.write_bits(extra, bits);
    }
}

const COMMAND_CODE_COUNT: usize = 24;
const COMMAND_TABLE_SIZE: usize = 2 * COMMAND_CODE_COUNT * COMMAND_CODE_COUNT;
const COMMAND_TABLE: [u32; COMMAND_TABLE_SIZE] = {
    let mut table = [0_u32; COMMAND_TABLE_SIZE];
    let mut insert_code = 0;
    while insert_code < COMMAND_CODE_COUNT {
        let mut copy_code = 0;
        while copy_code < COMMAND_CODE_COUNT {
            let extra_bits = INSERT_EXTRA_BITS[insert_code] + COPY_EXTRA_BITS[copy_code];
            let mut use_last = 0;
            while use_last < 2 {
                let symbol =
                    combine_length_codes(insert_code as u8, copy_code as u8, use_last == 1) as u32;
                table[(use_last * COMMAND_CODE_COUNT + insert_code) * COMMAND_CODE_COUNT
                    + copy_code] = symbol | ((extra_bits as u32) << 16);
                use_last += 1;
            }
            copy_code += 1;
        }
        insert_code += 1;
    }
    table
};

#[derive(Clone, Copy)]
pub(super) struct InsertEncoding {
    code: u8,
}

impl InsertEncoding {
    #[inline(always)]
    pub(super) fn new(length: usize) -> Self {
        Self {
            code: INSERT.encode_code(length) as u8,
        }
    }

    #[inline(always)]
    pub(super) fn command(self, copy_length_code: usize, use_last_distance: bool) -> (u16, u8) {
        let copy_code = COPY.encode_code(copy_length_code);
        let packed = packed_command(self.code, copy_code, use_last_distance);
        ((packed & 0xffff) as u16, (packed >> 16) as u8)
    }
}

#[inline(always)]
fn packed_command(insert_code: u8, copy_code: usize, use_last_distance: bool) -> u32 {
    let index = (usize::from(use_last_distance) * COMMAND_CODE_COUNT + usize::from(insert_code))
        * COMMAND_CODE_COUNT
        + copy_code;
    COMMAND_TABLE[index]
}

impl ExplicitCommand {
    pub(super) fn for_lengths(insert_length: usize, copy_length: usize) -> Self {
        Self::for_insert_and_copy_code(insert_length, copy_length, false)
    }

    #[inline(always)]
    pub(super) fn for_insert_and_copy_code(
        insert_length: usize,
        copy_length_code: usize,
        use_last_distance: bool,
    ) -> Self {
        let insert = INSERT.encode(insert_length);
        let copy = COPY.encode(copy_length_code);
        let symbol = packed_command(insert.code, usize::from(copy.code), use_last_distance) as u16;
        Self {
            symbol,
            insert_extra: insert.extra,
            copy_extra: copy.extra,
            insert_bits: insert.extra_bits,
            copy_bits: copy.extra_bits,
        }
    }

    pub(super) const fn requires_distance(self) -> bool {
        self.symbol >= 128
    }

    pub(super) const fn extra_bit_count(self) -> u8 {
        self.insert_bits + self.copy_bits
    }

    pub(super) fn packed_extra(self) -> (u64, u8) {
        let bits = self.insert_bits + self.copy_bits;
        debug_assert!(bits <= 48);
        let extra = u64::from(self.insert_extra) | (u64::from(self.copy_extra) << self.insert_bits);
        (extra, bits)
    }

    pub(super) fn write_extra(self, writer: &mut BitWriter) {
        let (extra, bits) = self.packed_extra();
        writer.write_bits(extra, bits);
    }
}

// The parser prices many more commands than it emits. Resolve common
// lengths by lookup without duplicating the RFC length ranges.
struct LengthAlphabet {
    bases: [usize; 24],
    extra_bits: [u8; 24],
    short: [u8; 256],
}

const INSERT: LengthAlphabet = LengthAlphabet::new(INSERT_BASE, INSERT_EXTRA_BITS);
const COPY: LengthAlphabet = LengthAlphabet::new(COPY_BASE, COPY_EXTRA_BITS);

impl LengthAlphabet {
    const fn new(bases: [usize; 24], extra_bits: [u8; 24]) -> Self {
        let mut short = [0; 256];
        let mut length = bases[0];
        let mut code = 0;
        while length < short.len() {
            if length == bases[code + 1] {
                code += 1;
            }
            short[length] = code as u8;
            length += 1;
        }
        Self {
            bases,
            extra_bits,
            short,
        }
    }

    #[inline]
    fn encode_code(&self, length: usize) -> usize {
        debug_assert!(length >= self.bases[0] && length <= 1 << 24);
        if length < self.short.len() {
            usize::from(self.short[length])
        } else {
            self.bases.partition_point(|&base| base <= length) - 1
        }
    }

    #[inline]
    fn encode(&self, length: usize) -> LengthCode {
        let code = self.encode_code(length);
        LengthCode {
            code: code as u8,
            extra: (length - self.bases[code]) as u32,
            extra_bits: self.extra_bits[code],
        }
    }
}

const fn combine_length_codes(insert_code: u8, copy_code: u8, use_last_distance: bool) -> u16 {
    let low_bits = ((copy_code & 7) | ((insert_code & 7) << 3)) as usize;
    if use_last_distance && insert_code < 8 && copy_code < 16 {
        return (if copy_code < 8 {
            low_bits
        } else {
            low_bits | 64
        }) as u16;
    }

    let mut offset = 2 * ((copy_code >> 3) as usize + 3 * (insert_code >> 3) as usize);
    offset = (offset << 5) + 0x40 + ((0x520d40_usize >> offset) & 0xc0);
    (offset | low_bits) as u16
}

#[cfg(test)]
mod tests {
    use super::{ExplicitCommand, InsertCommand};
    use crate::encode::bit_writer::BitWriter;

    #[test]
    fn short_lookup_and_long_search_agree_with_length_ranges() {
        for alphabet in [&super::INSERT, &super::COPY] {
            for (index, &base) in alphabet.bases.iter().enumerate() {
                let last = base + (1 << alphabet.extra_bits[index]) - 1;
                for length in [base, last.min(1 << 24), 255, 256] {
                    if (base..=last).contains(&length) {
                        let encoded = alphabet.encode(length);
                        assert_eq!(usize::from(encoded.code), index);
                        assert_eq!(encoded.extra as usize, length - base);
                    }
                }
            }
        }
    }

    #[test]
    fn insert_commands_match_reference_length_combination() {
        assert_eq!(InsertCommand::for_length(5).symbol, 170);
        assert_eq!(InsertCommand::for_length(10).symbol, 258);
        assert_eq!(InsertCommand::for_length(130).symbol, 450);
    }

    #[test]
    fn writes_insert_extra_bits() {
        let command = InsertCommand::for_length(147);

        let mut writer = BitWriter::default();
        command.write_extra(&mut writer);
        assert_eq!(writer.finish(), [17]);
    }

    #[test]
    fn maps_explicit_command_groups() {
        assert_eq!(ExplicitCommand::for_lengths(0, 2).symbol, 128);
        assert_eq!(ExplicitCommand::for_lengths(10, 2).symbol, 256);
        assert_eq!(ExplicitCommand::for_lengths(130, 2).symbol, 448);
        assert_eq!(ExplicitCommand::for_lengths(10, 70).symbol, 512);
        assert_eq!(ExplicitCommand::for_lengths(130, 70).symbol, 640);
    }

    #[test]
    fn last_distance_uses_compact_command_range() {
        let command = ExplicitCommand::for_insert_and_copy_code(0, 2, true);
        assert_eq!(command.symbol, 0);
        assert!(!command.requires_distance());

        let command = ExplicitCommand::for_insert_and_copy_code(5, 7, true);
        assert_eq!(command.symbol, 45);
        assert!(!command.requires_distance());
    }

    #[test]
    fn reports_explicit_extra_bit_count() {
        assert_eq!(ExplicitCommand::for_lengths(5, 7).extra_bit_count(), 0);
        assert_eq!(ExplicitCommand::for_lengths(147, 79).extra_bit_count(), 11);
    }

    #[test]
    fn writes_insert_then_copy_extras() {
        let command = ExplicitCommand::for_lengths(147, 79);
        assert_eq!(command.symbol, 640);

        let mut writer = BitWriter::default();
        command.write_extra(&mut writer);
        assert_eq!(writer.finish(), [0b0101_0001, 0b0000_0010]);
    }
}
