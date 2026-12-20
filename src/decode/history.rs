#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HistoryError {
    InvalidDistance,
}

// x86-64 lowers the 128-bit variable shift into a long branch sequence;
// a table is cheaper there. AArch64 keeps the checked shift.
#[cfg(target_arch = "x86_64")]
const SHORT_COPY_MASKS: [u128; 17] = {
    let mut masks = [0_u128; 17];
    let mut count = 1;
    while count <= 16 {
        masks[count] = u128::MAX >> (128 - count * 8);
        count += 1;
    }
    masks
};

const SHORT_COPY_MASKS_U64: [u64; 9] = {
    let mut masks = [0_u64; 9];
    let mut count = 1;
    while count <= 8 {
        masks[count] = u64::MAX >> (64 - count * 8);
        count += 1;
    }
    masks
};

/// Bytes before `start` belong to this call, possibly to earlier metablocks.
/// Only older bytes live in the retained history.
pub(super) struct Output<'a> {
    pub(super) bytes: &'a mut [u8],
    pub(super) start: usize,
    pub(super) history: &'a History,
}

#[derive(Debug)]
pub(super) struct History {
    buffer: Vec<u8>,
    allow_overcopy: bool,
    ring_size: usize,
    ring_mask: usize,
    window_size: usize,
    write: usize,
    previous: u8,
    second_previous: u8,
}

impl History {
    pub(super) fn new(window_bits: u8) -> Self {
        debug_assert!((10..=24).contains(&window_bits));
        let ring_size = 1_usize << window_bits;
        Self {
            buffer: Vec::new(),
            allow_overcopy: false,
            ring_size,
            ring_mask: ring_size - 1,
            window_size: ring_size - 16,
            write: 0,
            previous: 0,
            second_previous: 0,
        }
    }

    pub(super) fn for_owned_output(window_bits: u8) -> Self {
        Self {
            allow_overcopy: true,
            ..Self::new(window_bits)
        }
    }

    pub(super) fn previous_bytes(&self) -> (u8, u8) {
        (self.previous, self.second_previous)
    }

    pub(super) fn max_backward_distance(&self) -> usize {
        self.distance_limit(0)
    }

    pub(super) fn distance_limit(&self, written: usize) -> usize {
        (self.buffer.len() + written).min(self.window_size)
    }

    pub(super) fn context(&self, prefix: &[u8]) -> (u8, u8) {
        match prefix {
            [.., second, last] => (*last, *second),
            [last] => (*last, self.previous),
            [] => self.previous_bytes(),
        }
    }

    #[cfg(test)]
    fn push(&mut self, byte: u8) {
        self.push_slice(&[byte]);
    }

    /// Retain only the suffix addressable by a future call. A completed
    /// stream needs no backing storage, only its final context.
    pub(super) fn commit(&mut self, bytes: &[u8], done: bool) {
        if done {
            (self.previous, self.second_previous) = self.context(bytes);
            self.buffer = Vec::new();
            self.write = 0;
        } else {
            self.push_slice(bytes);
        }
    }

    pub(super) fn push_slice(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }

        let bytes = &bytes[bytes.len().saturating_sub(self.window_size)..];
        (self.previous, self.second_previous) = self.context(bytes);

        let mut remaining = bytes;
        if self.buffer.len() < self.ring_size {
            let len = self.buffer.len();
            let grow = remaining.len().min(self.ring_size - len);
            let capacity = self.buffer.capacity();
            if len + grow > capacity {
                // Uneven output chunks can make Vec's last doubling reserve
                // nearly two rings. Keep geometric growth, capped at one.
                let target = (capacity * 2).max(8).max(len + grow).min(self.ring_size);
                self.buffer.reserve_exact(target - len);
            }
            self.buffer.extend_from_slice(&remaining[..grow]);
            self.write = self.buffer.len() & self.ring_mask;
            remaining = &remaining[grow..];
        }

        while !remaining.is_empty() {
            let contiguous = remaining.len().min(self.ring_size - self.write);
            let end = self.write + contiguous;
            self.buffer[self.write..end].copy_from_slice(&remaining[..contiguous]);
            self.write = end & self.ring_mask;
            remaining = &remaining[contiguous..];
        }
    }

    /// Copy from the logical concatenation of the retained ring and output.
    /// Once the source reaches this call, expand directly in the destination.
    #[inline(always)]
    pub(super) fn copy_at(
        &self,
        output: &mut [u8],
        start: usize,
        distance: usize,
        count: usize,
    ) -> Result<usize, HistoryError> {
        if distance == 0 || distance > self.distance_limit(start) {
            return Err(HistoryError::InvalidDistance);
        }
        let remaining = output
            .len()
            .checked_sub(start)
            .expect("copy starts within output");
        // Only the one-shot decoder owns the suffix. A full word may
        // overlap the destination, but the first count bytes come from
        // the produced prefix. Spare bytes are overwritten or truncated.
        if self.allow_overcopy
            && count <= 16
            && distance >= count
            && remaining >= 16
            && distance <= start
        {
            output.copy_within(start - distance..start - distance + 16, start);
            return Ok(count);
        }
        // Mask short stores to preserve a streaming caller's suffix.
        if count <= 8 && distance >= count && distance <= start && remaining >= 8 {
            // SAFETY: source `[start-distance, start-distance+count)` precedes
            // destination `[start, start+8)` in `output`, and both 8-byte
            // accesses fit inside the output slice.
            unsafe {
                let base = output.as_mut_ptr();
                let source = base.add(start - distance).cast::<u64>();
                let target = base.add(start).cast::<u64>();
                let value = u64::from_le(source.read_unaligned());
                let old = u64::from_le(target.read_unaligned());
                let mask = SHORT_COPY_MASKS_U64[count];
                target.write_unaligned(((value & mask) | (old & !mask)).to_le());
            }
            return Ok(count);
        }
        if count <= 16 && distance >= count && remaining >= 16 {
            if distance <= start {
                // SAFETY: source precedes destination and both 16-byte accesses
                // fit inside `output`; the masked store preserves the suffix.
                unsafe {
                    let base = output.as_mut_ptr();
                    let source = base.add(start - distance).cast::<u128>();
                    let target = base.add(start).cast::<u128>();
                    let value = u128::from_le(source.read_unaligned());
                    let old = u128::from_le(target.read_unaligned());
                    #[cfg(target_arch = "x86_64")]
                    let mask = SHORT_COPY_MASKS[count];
                    #[cfg(not(target_arch = "x86_64"))]
                    let mask = u128::MAX.checked_shr((128 - count * 8) as u32).unwrap_or(0);
                    target.write_unaligned(((value & mask) | (old & !mask)).to_le());
                }
                return Ok(count);
            }
            if distance - start >= count {
                let index = self.write.wrapping_sub(distance - start) & self.ring_mask;
                let source = &self.buffer[index..];
                if let Some(word) = source.first_chunk() {
                    let value = u128::from_le_bytes(*word);
                    let target = &mut output[start..start + 16];
                    let old = u128::from_le_bytes(target[..].try_into().unwrap());
                    #[cfg(target_arch = "x86_64")]
                    let mask = SHORT_COPY_MASKS[count];
                    #[cfg(not(target_arch = "x86_64"))]
                    let mask = u128::MAX.checked_shr((128 - count * 8) as u32).unwrap_or(0);
                    target.copy_from_slice(&((value & mask) | (old & !mask)).to_le_bytes());
                    return Ok(count);
                }
            }
        }
        if (17..=64).contains(&count)
            && distance <= start
            && distance >= count
            && remaining >= count
        {
            // SAFETY: `start >= distance >= count` and `start + count <=
            // output.len()`, so source `[start-distance, start-distance+count)`
            // lies before destination `[start, start+count)` inside `output`.
            // Unaligned 16-byte copies cover the span with overlapping blocks;
            // any overlap repeats identical source bytes.
            unsafe {
                let base = output.as_mut_ptr();
                let source = base.add(start - distance);
                let target = base.add(start);
                if count <= 32 {
                    let head = source.cast::<u128>().read_unaligned();
                    let tail = source.add(count - 16).cast::<u128>().read_unaligned();
                    target.cast::<u128>().write_unaligned(head);
                    target.add(count - 16).cast::<u128>().write_unaligned(tail);
                } else {
                    let head0 = source.cast::<u128>().read_unaligned();
                    let head1 = source.add(16).cast::<u128>().read_unaligned();
                    let tail0 = source.add(count - 32).cast::<u128>().read_unaligned();
                    let tail1 = source.add(count - 16).cast::<u128>().read_unaligned();
                    target.cast::<u128>().write_unaligned(head0);
                    target.add(16).cast::<u128>().write_unaligned(head1);
                    target.add(count - 32).cast::<u128>().write_unaligned(tail0);
                    target.add(count - 16).cast::<u128>().write_unaligned(tail1);
                }
            }
            return Ok(count);
        }
        Ok(self.copy_general(output, start, distance, count))
    }

    // Keep the ring splits and overlapping expansion out of the command loop.
    #[inline(never)]
    fn copy_general(
        &self,
        output: &mut [u8],
        start: usize,
        distance: usize,
        count: usize,
    ) -> usize {
        let produced = count.min(output.len() - start);
        let end = start + produced;
        let mut pos = start;
        if distance > start {
            let older = distance - start;
            pos += older.min(produced);
            if pos > start {
                self.copy_history_prefix(older, &mut output[start..pos]);
            }
        }
        if pos < end {
            let from = pos - distance;
            // Keep the source fixed: each iteration doubles the valid pattern.
            while pos < end {
                let len = (end - pos).min(pos - from);
                output.copy_within(from..from + len, pos);
                pos += len;
            }
        }
        produced
    }

    #[cfg(test)]
    pub(super) fn copy_into(
        &mut self,
        distance: usize,
        count: usize,
        output: &mut [u8],
    ) -> Result<usize, HistoryError> {
        let produced = self.copy_at(output, 0, distance, count)?;
        self.push_slice(&output[..produced]);
        Ok(produced)
    }

    fn copy_history_prefix(&self, distance: usize, output: &mut [u8]) {
        debug_assert!(!output.is_empty());
        debug_assert!(output.len() <= distance);
        debug_assert!(distance <= self.max_backward_distance());

        if self.buffer.len() < self.ring_size {
            let start = self.buffer.len() - distance;
            output.copy_from_slice(&self.buffer[start..start + output.len()]);
            return;
        }

        let start = (self.write + self.ring_size - distance) & self.ring_mask;
        let output_len = output.len();
        let first = output_len.min(self.ring_size - start);
        output[..first].copy_from_slice(&self.buffer[start..start + first]);
        if first < output_len {
            output[first..].copy_from_slice(&self.buffer[..output_len - first]);
        }
    }

    #[cfg(test)]
    fn allocated_len(&self) -> usize {
        self.buffer.len()
    }
}

#[cfg(test)]
mod tests {
    use super::{History, HistoryError};

    #[test]
    fn starts_without_allocating_the_full_window() {
        let history = History::new(24);
        assert_eq!(history.allocated_len(), 0);
        assert_eq!(history.max_backward_distance(), 0);
    }

    #[test]
    fn history_growth_stays_within_the_ring_for_uneven_chunks() {
        for chunk in [257, 960, 1024, 4096] {
            let mut history = History::new(10);
            let bytes = vec![42; chunk];
            for _ in 0..6 {
                history.commit(&bytes, false);
                assert!(
                    history.buffer.capacity() <= history.ring_size,
                    "chunk={chunk}"
                );
            }
            assert_eq!(history.max_backward_distance(), 1024 - 16);
            history.commit(&[], true);
            assert_eq!(history.buffer.capacity(), 0);
        }
    }

    #[test]
    fn tracks_literal_context_bytes() {
        let mut history = History::new(10);
        assert_eq!(history.previous_bytes(), (0, 0));

        history.push(b'a');
        assert_eq!(history.previous_bytes(), (b'a', 0));

        history.push(b'b');
        assert_eq!(history.previous_bytes(), (b'b', b'a'));
    }

    #[test]
    fn bulk_push_tracks_context_bytes() {
        let mut history = History::new(10);
        history.push(b'x');
        history.push_slice(b"a");
        assert_eq!(history.previous_bytes(), (b'a', b'x'));

        history.push_slice(b"bcdef");
        assert_eq!(history.previous_bytes(), (b'f', b'e'));
    }

    #[test]
    fn copies_non_overlapping_history() {
        let mut history = History::new(10);
        history.push_slice(b"abcd");
        let mut output = [0; 4];

        assert_eq!(history.copy_into(4, 4, &mut output), Ok(4));
        assert_eq!(&output, b"abcd");
        assert_eq!(history.previous_bytes(), (b'd', b'c'));
    }

    #[test]
    fn fast_non_overlapping_copies_preserve_unwritten_bytes() {
        let history = History::new(10);
        for count in [2_usize, 4, 8, 9, 16, 17, 32, 33, 64] {
            for distance in [count, count + 1, 37, 64] {
                if distance < count {
                    continue;
                }
                let start = 96_usize;
                let mut output = vec![0u8; start + count + 16];
                for (index, byte) in output[..start].iter_mut().enumerate() {
                    *byte = (index * 37 + 11) as u8;
                }
                let expected: Vec<u8> = (0..count)
                    .map(|offset| output[start - distance + offset])
                    .collect();
                output[start + count..].fill(0xee);
                let prefix = output[..start].to_vec();
                assert_eq!(
                    history.copy_at(&mut output, start, distance, count),
                    Ok(count)
                );
                assert_eq!(&output[start..start + count], expected.as_slice());
                assert!(output[start + count..].iter().all(|&byte| byte == 0xee));
                assert_eq!(&output[..start], prefix.as_slice());

                output[start..].fill(0xee);
                let owned = History::for_owned_output(10);
                assert_eq!(
                    owned.copy_at(&mut output, start, distance, count),
                    Ok(count)
                );
                assert_eq!(&output[..start], prefix.as_slice());
                assert_eq!(&output[start..start + count], expected.as_slice());
            }
        }
    }

    #[test]
    fn overlapping_copy_observes_bytes_it_just_produced() {
        let mut history = History::new(10);
        history.push_slice(b"abc");
        let mut output = [0; 8];

        assert_eq!(history.copy_into(3, 8, &mut output), Ok(8));
        assert_eq!(&output, b"abcabcab");
    }

    #[test]
    fn distance_one_copy_scales_without_per_byte_history_lookup() {
        let mut history = History::new(10);
        history.push(b'z');
        let mut output = [0; 257];

        assert_eq!(history.copy_into(1, output.len(), &mut output), Ok(257));
        assert!(output.iter().all(|&byte| byte == b'z'));
        assert_eq!(history.previous_bytes(), (b'z', b'z'));
    }

    #[test]
    fn rejects_distances_before_the_start_or_past_the_window() {
        let mut history = History::new(10);
        history.push_slice(b"abc");
        let mut output = [0; 1];

        assert_eq!(
            history.copy_into(4, 1, &mut output),
            Err(HistoryError::InvalidDistance)
        );

        for byte in 0..=u8::MAX {
            history.push(byte);
        }
        while history.max_backward_distance() < 1008 {
            history.push(0);
        }
        assert_eq!(history.max_backward_distance(), 1008);
        assert_eq!(
            history.copy_into(1009, 1, &mut output),
            Err(HistoryError::InvalidDistance)
        );
    }

    #[test]
    fn wraps_without_changing_distance_semantics() {
        let mut history = History::new(10);
        let mut model = Vec::new();
        for index in 0..1300_usize {
            let byte = index.wrapping_mul(37) as u8;
            history.push(byte);
            model.push(byte);
        }

        for distance in [1, 17, 511, 1008] {
            let mut output = [0; 1];
            history.copy_into(distance, 1, &mut output).unwrap();
            let expected = model[model.len() - distance];
            assert_eq!(output[0], expected, "distance {distance}");
            model.push(expected);
        }
    }

    #[test]
    fn bulk_push_wraps_without_changing_distance_semantics() {
        let bytes = (0..2500_usize)
            .map(|index| index.wrapping_mul(53) as u8)
            .collect::<Vec<_>>();
        let mut history = History::new(10);
        for chunk in bytes.chunks(600) {
            history.push_slice(chunk);
        }
        let mut model = bytes;

        for distance in [1, 17, 511, 1008] {
            let mut output = [0; 1];
            history.copy_into(distance, 1, &mut output).unwrap();
            let expected = model[model.len() - distance];
            assert_eq!(output[0], expected, "distance {distance}");
            model.push(expected);
        }
    }

    #[test]
    fn overlapping_copy_reads_seed_across_ring_boundary() {
        let bytes = (0..1100_usize).map(|index| index as u8).collect::<Vec<_>>();
        let mut history = History::new(10);
        history.push_slice(&bytes[..1000]);
        history.push_slice(&bytes[1000..]);
        let mut output = [0; 64];
        let distance = 100;

        history
            .copy_into(distance, output.len(), &mut output)
            .unwrap();
        assert_eq!(
            &output[..],
            &bytes[bytes.len() - distance..bytes.len() - distance + 64]
        );
    }

    #[test]
    fn match_crosses_ring_current_output_and_its_own_destination() {
        let mut history = History::new(10);
        history.commit(b"abc", false);
        let mut output = [0; 17];
        output[..2].copy_from_slice(b"de");
        assert_eq!(history.copy_at(&mut output, 2, 5, 15), Ok(15));
        assert_eq!(&output, b"deabcdeabcdeabcde");
        history.commit(&output, true);
        assert_eq!(history.buffer.capacity(), 0);
    }

    #[test]
    fn partial_output_preserves_remaining_copy_for_the_caller() {
        let mut history = History::new(10);
        history.push_slice(b"xyz");
        let mut output = [0; 2];

        assert_eq!(history.copy_into(3, 5, &mut output), Ok(2));
        assert_eq!(&output, b"xy");

        let mut rest = [0; 3];
        assert_eq!(history.copy_into(3, 3, &mut rest), Ok(3));
        assert_eq!(&rest, b"zxy");
    }
}
