use super::prefix_code::SymbolCode;

#[derive(Debug, Default)]
pub(super) struct BitWriter {
    bytes: Vec<u8>,
    drained: usize,
    pending: u64,
    used: u8,
}

/// An append-only position, valid until the writer is drained or rewound past it.
pub(super) struct Checkpoint {
    bytes: usize,
    pending: u64,
    used: u8,
}

impl BitWriter {
    pub(super) fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            bytes: self.bytes.len() - self.drained,
            pending: self.pending,
            used: self.used,
        }
    }

    pub(super) fn bits_since(&self, start: &Checkpoint) -> usize {
        self.bit_len() - (start.bytes * 8 + usize::from(start.used))
    }

    pub(super) fn rewind(&mut self, start: Checkpoint) {
        self.bytes.truncate(self.drained + start.bytes);
        self.pending = start.pending;
        self.used = start.used;
    }

    #[inline(always)]
    pub(super) fn write_bits(&mut self, mut value: u64, mut count: u8) {
        if count == 0 {
            return;
        }
        debug_assert!(count <= u64::BITS as u8);

        let total = u16::from(self.used) + u16::from(count);
        if total <= u64::BITS as u16 {
            self.pending |= (value & low_mask(count)) << self.used;
            self.used = total as u8;
            if self.used == u64::BITS as u8 {
                self.flush_word();
            }
            return;
        }

        let take = u64::BITS as u8 - self.used;
        self.pending |= (value & low_mask(take)) << self.used;
        value >>= take;
        count -= take;
        self.flush_word();

        self.pending = value & low_mask(count);
        self.used = count;
    }

    /// Writes a prefix code of at most 15 bits (zero bits for a one-symbol
    /// tree). This is the hot path for symbol and literal streams.
    #[inline(always)]
    pub(super) fn write_code(&mut self, code: u16, count: u8) {
        debug_assert!(count <= 15);
        let total = u16::from(self.used) + u16::from(count);
        if total <= u64::BITS as u16 {
            self.pending |= u64::from(code) << self.used;
            self.used = total as u8;
            if self.used == u64::BITS as u8 {
                self.flush_word();
            }
            return;
        }
        let take = u64::BITS as u8 - self.used;
        self.pending |= u64::from(code) << self.used;
        self.flush_word();
        self.pending = u64::from(code >> take);
        self.used = total as u8 - 64;
    }

    #[inline(always)]
    pub(super) fn write_code_extra(
        &mut self,
        code: u16,
        code_bits: u8,
        extra: u64,
        extra_bits: u8,
    ) {
        debug_assert!(code_bits <= 15);
        debug_assert!(code_bits + extra_bits <= 64);
        let total = code_bits + extra_bits;
        let value = u64::from(code) | (extra << code_bits);
        let full = self.used + total;
        if full <= 64 {
            self.pending |= value << self.used;
            self.used = full;
            if self.used == 64 {
                self.flush_word();
            }
            return;
        }
        let take = 64 - self.used;
        self.pending |= value << self.used;
        self.flush_word();
        self.pending = value >> take;
        self.used = full - 64;
    }

    #[inline]
    pub(super) fn write_literal_codes(&mut self, literals: &[u8], codes: &[SymbolCode]) {
        debug_assert_eq!(codes.len(), 256);
        let mut pending = self.pending;
        let mut used = self.used;
        self.bytes.reserve(literals.len() * 2 + 8);
        let start = self.bytes.len();
        let output = self.bytes.as_mut_ptr();
        let mut written = 0_usize;
        for &literal in literals {
            // SAFETY: literal is a byte and codes has 256 entries.
            let code = unsafe { *codes.get_unchecked(usize::from(literal)) };
            debug_assert!(code.bits <= 15);
            let total = used + code.bits;
            if total <= 64 {
                pending |= u64::from(code.reversed) << used;
                used = total;
                if used == 64 {
                    // SAFETY: reserve covers all flushed words.
                    unsafe {
                        output
                            .add(start + written)
                            .cast::<u64>()
                            .write_unaligned(pending.to_le());
                    }
                    written += 8;
                    pending = 0;
                    used = 0;
                }
            } else {
                let take = 64 - used;
                pending |= u64::from(code.reversed) << used;
                // SAFETY: reserve covers all flushed words.
                unsafe {
                    output
                        .add(start + written)
                        .cast::<u64>()
                        .write_unaligned(pending.to_le());
                }
                written += 8;
                pending = u64::from(code.reversed) >> take;
                used = total - 64;
            }
        }
        // SAFETY: all bytes below `written` were initialized above.
        unsafe {
            self.bytes.set_len(start + written);
        }
        self.pending = pending;
        self.used = used;
    }

    #[inline(always)]
    pub(super) fn write_prefix(&mut self, code: u16, count: u8) {
        if count == 0 {
            return;
        }
        debug_assert!(count <= u16::BITS as u8);
        let reversed = code.reverse_bits() >> (u16::BITS as u8 - count);
        self.write_bits(u64::from(reversed), count);
    }

    pub(super) fn bit_len(&self) -> usize {
        (self.bytes.len() - self.drained) * 8 + usize::from(self.used)
    }

    /// Copies completed bytes into `output`, retaining any that do not fit.
    /// Returns the number of bytes copied. Sub-byte remainders stay pending so
    /// the stream can continue from them later.
    pub(super) fn drain_bytes(&mut self, output: &mut [u8]) -> usize {
        self.flush_complete_pending();
        let queued = &self.bytes[self.drained..];
        let count = output.len().min(queued.len());
        output[..count].copy_from_slice(&queued[..count]);
        self.drained += count;
        // Move at most as many bytes as we have drained since the last
        // compaction, even when the caller takes one byte at a time.
        if self.drained >= self.bytes.len() - self.drained {
            self.compact();
        }
        count
    }

    /// Number of bytes immediately available to [`Self::drain_bytes`].
    pub(super) fn queued_bytes(&mut self) -> usize {
        self.flush_complete_pending();
        self.bytes.len() - self.drained
    }

    fn compact(&mut self) {
        self.bytes.drain(..self.drained);
        self.drained = 0;
    }

    fn flush_complete_pending(&mut self) {
        let whole_bits = usize::from(self.used) & !7;
        if whole_bits > 0 {
            let pending = self.pending.to_le_bytes();
            self.bytes.extend_from_slice(&pending[..whole_bits / 8]);
            self.pending >>= whole_bits;
            self.used -= whole_bits as u8;
        }
    }

    pub(super) fn align_to_byte(&mut self) {
        if self.used == 0 {
            return;
        }

        let byte_count = usize::from(self.used.div_ceil(8));
        let pending = self.pending.to_le_bytes();
        self.bytes.extend_from_slice(&pending[..byte_count]);
        self.pending = 0;
        self.used = 0;
    }

    pub(super) fn write_bytes(&mut self, bytes: &[u8]) {
        assert_eq!(self.used, 0, "byte writes require byte alignment");
        self.bytes.extend_from_slice(bytes);
    }

    pub(super) fn finish(mut self) -> Vec<u8> {
        self.align_to_byte();
        if self.drained != 0 {
            self.compact();
        }
        self.bytes
    }

    #[cold]
    fn flush_word(&mut self) {
        self.bytes.extend_from_slice(&self.pending.to_le_bytes());
        self.pending = 0;
        self.used = 0;
    }
}

#[inline(always)]
const fn low_mask(bits: u8) -> u64 {
    debug_assert!(bits > 0 && bits <= 64);
    u64::MAX >> (64 - bits)
}

#[cfg(test)]
mod tests {
    use super::BitWriter;

    #[test]
    fn packs_integer_bits_lsb_first() {
        let mut writer = BitWriter::default();
        writer.write_bits(0b110, 3);
        writer.write_bits(0b0010, 4);
        writer.write_bits(0b110, 3);

        assert_eq!(writer.finish(), vec![0b0001_0110, 0b0000_0011]);
    }

    #[test]
    fn writes_prefix_bits_most_significant_first() {
        let mut writer = BitWriter::default();
        writer.write_prefix(0b110, 3);
        writer.write_prefix(0b01, 2);

        assert_eq!(writer.finish(), vec![0b0001_0011]);
    }

    #[test]
    fn packs_across_byte_boundaries() {
        let mut writer = BitWriter::default();
        writer.write_bits(0b101, 3);
        writer.write_bits(0xabcd, 16);
        writer.write_bits(0b11, 2);

        assert_eq!(writer.finish(), vec![0x6d, 0x5e, 0x1d]);
    }

    #[test]
    fn packs_across_word_boundaries() {
        let mut writer = BitWriter::default();
        writer.write_bits(u64::MAX >> 3, 61);
        writer.write_bits(0b101_0110, 7);

        let bytes = writer.finish();
        assert_eq!(bytes.len(), 9);
        assert_eq!(&bytes[..7], &[0xff; 7]);
        assert_eq!(bytes[7], 0xdf);
        assert_eq!(bytes[8], 0x0a);
    }

    #[test]
    fn reports_unaligned_bit_length() {
        let mut writer = BitWriter::default();
        writer.write_bits(0b101, 3);
        assert_eq!(writer.bit_len(), 3);
        writer.write_bits(0xff, 8);
        assert_eq!(writer.bit_len(), 11);
    }

    #[test]
    fn nested_rewinds_restore_partial_words() {
        for offset in 0..64 {
            let mut writer = BitWriter::default();
            writer.write_bits(42, 64);
            writer.write_bits(u64::MAX, offset);
            let outer = writer.checkpoint();
            writer.write_bits(7, 3);
            let inner = writer.checkpoint();
            writer.write_bits(u64::MAX, 64);
            writer.write_bits(1, 1);
            assert_eq!(writer.bits_since(&inner), 65);
            writer.rewind(inner);
            assert_eq!(writer.bits_since(&outer), 3);
            writer.rewind(outer);
            writer.write_bits(0, 64);

            let mut expected = BitWriter::default();
            expected.write_bits(42, 64);
            expected.write_bits(u64::MAX, offset);
            expected.write_bits(0, 64);
            assert_eq!(writer.finish(), expected.finish());
        }
    }

    #[test]
    fn partial_drain_preserves_checkpoint_offsets_and_finish_suffix() {
        let mut writer = BitWriter::default();
        writer.write_bytes(b"abcdef");
        writer.write_bits(5, 3);
        let mut first = [0; 2];
        assert_eq!(writer.drain_bytes(&mut first), 2);
        assert_eq!(&first, b"ab");
        assert_eq!(writer.bit_len(), 35);
        let mark = writer.checkpoint();
        writer.write_bits(0xff, 8);
        assert_eq!(writer.bits_since(&mark), 8);
        writer.rewind(mark);
        writer.write_bits(1, 5);
        assert_eq!(writer.finish(), b"cdef\x0d");
    }

    #[test]
    fn drain_bytes_retains_overflow_and_resumes() {
        let mut writer = BitWriter::default();
        writer.write_bits(0xdeadbeef, 32);

        let mut output = [0_u8; 2];
        assert_eq!(writer.drain_bytes(&mut output), 2);
        assert_eq!(output, [0xef, 0xbe]);
        assert_eq!(writer.queued_bytes(), 2);

        writer.write_bits(0xa5, 3);
        let mut rest = [0_u8; 8];
        assert_eq!(writer.drain_bytes(&mut rest), 2);
        assert_eq!(&rest[..2], &[0xad, 0xde]);
        assert_eq!(writer.queued_bytes(), 0);

        // The three pending bits stay unaligned until a full byte completes.
        let mut none = [0_u8; 8];
        assert_eq!(writer.drain_bytes(&mut none), 0);
    }

    #[test]
    fn reports_length_after_full_word_flush() {
        let mut writer = BitWriter::default();
        writer.write_bits(u64::MAX, 64);
        assert_eq!(writer.bit_len(), 64);
        writer.write_bits(0b101, 3);
        assert_eq!(writer.bit_len(), 67);
    }

    #[test]
    fn byte_alignment_uses_zero_fill() {
        let mut writer = BitWriter::default();
        writer.write_bits(0b101, 3);
        writer.align_to_byte();
        writer.write_bytes(&[0xaa, 0x55]);

        assert_eq!(writer.finish(), vec![0b0000_0101, 0xaa, 0x55]);
    }
}
