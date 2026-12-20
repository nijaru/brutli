use std::mem::MaybeUninit;

use super::EncoderConfig;
use super::distance::RecentDistances;
use super::match_length;
use super::static_dictionary::DictionarySearch;

const HASH_MULTIPLIER: u32 = 0x1e35_a7bd;
const DEFAULT_BUCKET_BITS: u32 = 15;
const DEFAULT_BLOCK_BITS: u32 = 4;
const MAX_RECENT_DISTANCES: usize = 16;
const STORE_LOOKAHEAD: usize = 4;
const QUICK_LOOKAHEAD: usize = 8;
const HASH_MULTIPLIER_64: u64 = 0x1fe3_5a7b_d357_9bd3;
const LITERAL_BYTE_SCORE: usize = 135;
const DISTANCE_BIT_PENALTY: usize = 30;
const SCORE_BASE: usize = DISTANCE_BIT_PENALTY * usize::BITS as usize;
const MIN_SCORE: usize = SCORE_BASE + 100;
const LAZY_SCORE_DELTA: usize = 175;
const RANDOM_HEURISTICS_WINDOW: usize = 64;
/// Hash-bucket sentinel for positions that fell out of the window after
/// compaction; such entries are skipped during bucket scans.
const NO_POSITION: u32 = u32::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct MatchCommand {
    pub(super) insert_start: u32,
    pub(super) insert_length: u32,
    pub(super) copy_length_code: u32,
    pub(super) distance_code: u32,
}

#[derive(Debug, Default)]
pub(super) struct Parse {
    pub(super) commands: Vec<MatchCommand>,
    pub(super) tail_start: usize,
}

/// Streaming match finder: parses one chunk per call while keeping the hash
/// index and the recent-distance ring across chunk (metablock) boundaries.
/// Each call receives the stream from its start through the chunk's end, so
/// matches may reference already-emitted output from earlier chunks.
#[derive(Debug)]
pub(super) struct MatchFinder {
    quality: u8,
    hasher: QualityFiveHasher,
    recent_distances: RecentDistances,
    limits: SearchLimits,
    max_lazy_delays: usize,
    position: usize,
    apply_random_heuristics: usize,
}

impl MatchFinder {
    pub(super) fn new(config: EncoderConfig) -> Self {
        let quality = config.quality();
        Self {
            quality,
            hasher: QualityFiveHasher::new(quality),
            recent_distances: RecentDistances::default(),
            limits: SearchLimits {
                max_backward: config.max_backward_distance(),
                max_distance: config.max_distance(),
                search_depth: config.search_depth(),
            },
            max_lazy_delays: config.max_lazy_delays(),
            position: 0,
            apply_random_heuristics: RANDOM_HEURISTICS_WINDOW,
        }
    }

    pub(super) fn reset(&mut self) {
        // Counts are the sole authority for which ring slots may be read.
        // Leave the large position table allocated but make all slots stale.
        self.hasher.counts.fill(0);
        self.hasher.dictionary = DictionarySearch::default();
        self.recent_distances = RecentDistances::default();
        self.position = 0;
        self.apply_random_heuristics = RANDOM_HEURISTICS_WINDOW;
    }

    pub(super) fn snapshot_distances(&self) -> [usize; 4] {
        self.recent_distances.values()
    }

    pub(super) fn restore_distances(&mut self, snapshot: [usize; 4]) {
        self.recent_distances.restore(snapshot);
    }

    /// Compacts the position space after the caller dropped `dropped` bytes
    /// from the front of the window: hashed positions shift down, and entries
    /// that fell out of the window become stale and are skipped by bucket
    /// scans.
    pub(super) fn compact(&mut self, dropped: usize) {
        self.hasher.remap_positions(dropped);
        self.position = self.position.saturating_sub(dropped);
        self.apply_random_heuristics = self.apply_random_heuristics.saturating_sub(dropped);
    }

    /// Parses the chunk ending at `input.len()`, starting from the stream
    /// position carried over from the previous chunk. The pending literal run
    /// ending at the chunk boundary is reported via `tail_start`; the caller
    /// must emit it with this chunk and continue the next chunk from
    /// `input.len()`.
    pub(super) fn parse_chunk(&mut self, input: &[u8], input_start: usize) -> Parse {
        assert!(
            u32::try_from(input.len()).is_ok(),
            "match input exceeds u32 position range"
        );
        debug_assert_eq!(self.position, input_start);
        debug_assert!(input_start <= input.len());
        self.position = input.len();
        self.hasher.prepare_rows(input.len() - input_start);

        match self.quality {
            2 => self.parse_chunk_typed::<17, 2, 4, true, 4, 0, 4>(input, input_start),
            3..=4 => self.parse_chunk_typed::<17, 3, 4, true, 8, 1, 0>(input, input_start),
            5 | 10 | 11 => self.parse_chunk_typed::<15, 4, 4, false, 16, 4, 0>(input, input_start),
            6 => self.parse_chunk_typed::<15, 5, 4, false, 32, 4, 0>(input, input_start),
            7 => self.parse_chunk_typed::<15, 6, 10, false, 64, 4, 0>(input, input_start),
            8 => self.parse_chunk_typed::<15, 7, 10, false, 128, 4, 0>(input, input_start),
            9 => self.parse_chunk_typed::<15, 8, 16, false, 256, 4, 0>(input, input_start),
            _ => unreachable!("quality does not use the greedy match finder"),
        }
    }

    fn parse_chunk_typed<
        const BUCKET_BITS: u32,
        const BLOCK_BITS: u32,
        const NUM_LAST_DISTANCES: usize,
        const HASH5: bool,
        const SEARCH_DEPTH: usize,
        const MAX_LAZY_DELAYS: usize,
        const STORE_TAIL: usize,
    >(
        &mut self,
        input: &[u8],
        input_start: usize,
    ) -> Parse {
        debug_assert_eq!(self.hasher.counts.len(), 1_usize << BUCKET_BITS);
        debug_assert_eq!(self.hasher.block_bits, BLOCK_BITS);
        debug_assert_eq!(self.limits.search_depth, SEARCH_DEPTH);
        debug_assert_eq!(self.max_lazy_delays, MAX_LAZY_DELAYS);
        let lookahead = if HASH5 {
            QUICK_LOOKAHEAD
        } else {
            STORE_LOOKAHEAD
        };
        if input.len() <= lookahead {
            return Parse {
                commands: Vec::new(),
                tail_start: input_start,
            };
        }

        let end = input.len();
        let store_end = end - lookahead + 1;
        let mut commands = Vec::new();
        let mut position = input_start;
        let mut insert_start = input_start;
        let mut insert_length = 0_usize;
        let mut apply_random_heuristics = self.apply_random_heuristics;

        while position + lookahead < end {
            let mut result = self
                .hasher
                .find_longest_match::<
                    BUCKET_BITS,
                    BLOCK_BITS,
                    NUM_LAST_DISTANCES,
                    HASH5,
                    SEARCH_DEPTH,
                >(
                    input,
                    self.recent_distances.values(),
                    position,
                    end - position,
                    SearchLimits {
                        max_backward: position.min(self.limits.max_backward),
                        ..self.limits
                    },
                );

            if result.score > MIN_SCORE {
                let mut delayed = 0_usize;
                while delayed < MAX_LAZY_DELAYS {
                    let next_position = position + 1;
                    let recent = self.recent_distances.values();
                    let max_backward = next_position.min(self.limits.max_backward);
                    let next = if HASH5 {
                        // At Q3–4, a changed byte can hide a long match at
                        // the last distance. Probe it without another bucket
                        // search or dictionary lookup.
                        let distance = recent[0];
                        if distance == result.distance || distance > max_backward {
                            break;
                        }
                        let length = match_length(
                            input,
                            next_position - distance,
                            next_position,
                            end - next_position,
                        );
                        if length < 2 {
                            break;
                        }
                        SearchResult {
                            length,
                            length_code: length,
                            distance,
                            score: score_using_last_distance(length),
                        }
                    } else {
                        self.hasher.find_longest_match::<BUCKET_BITS, BLOCK_BITS, NUM_LAST_DISTANCES, HASH5, SEARCH_DEPTH>(
                            input,
                            recent,
                            next_position,
                            end - next_position,
                            SearchLimits { max_backward, ..self.limits },
                        )
                    };
                    if next.score >= result.score + LAZY_SCORE_DELTA {
                        position = next_position;
                        insert_length += 1;
                        result = next;
                        delayed += 1;
                        if position + lookahead >= end {
                            break;
                        }
                    } else {
                        break;
                    }
                }

                apply_random_heuristics = position
                    .saturating_add(2 * result.length)
                    .saturating_add(RANDOM_HEURISTICS_WINDOW);
                let max_backward = position.min(self.limits.max_backward);
                let distance_code = self
                    .recent_distances
                    .compute_code(result.distance, max_backward);
                if result.distance <= max_backward && distance_code != 0 {
                    self.recent_distances.push(result.distance);
                }

                commands.push(MatchCommand {
                    insert_start: insert_start as u32,
                    insert_length: insert_length as u32,
                    copy_length_code: result.length_code as u32,
                    distance_code: distance_code as u32,
                });

                let mut range_start = position + 2;
                let range_end = (position + result.length).min(store_end);
                if result.distance < (result.length >> 2) {
                    range_start = range_start
                        .max(position + result.length - (result.distance << 2))
                        .min(range_end);
                }
                if STORE_TAIL != 0 {
                    range_start = range_start.max(range_end.saturating_sub(STORE_TAIL));
                }
                self.hasher.store_range::<BUCKET_BITS, BLOCK_BITS, HASH5>(
                    input,
                    range_start,
                    range_end,
                );

                position += result.length;
                insert_start = position;
                insert_length = 0;
            } else {
                insert_length += 1;
                position += 1;

                if position > apply_random_heuristics {
                    if position > apply_random_heuristics + 4 * RANDOM_HEURISTICS_WINDOW {
                        let margin = (lookahead - 1).max(4);
                        let jump_end = (position + 16).min(end.saturating_sub(margin));
                        while position < jump_end {
                            self.hasher
                                .store::<BUCKET_BITS, BLOCK_BITS, HASH5>(input, position);
                            position += 4;
                            insert_length += 4;
                        }
                    } else {
                        let margin = (lookahead - 1).max(2);
                        let jump_end = (position + 8).min(end.saturating_sub(margin));
                        while position < jump_end {
                            self.hasher
                                .store::<BUCKET_BITS, BLOCK_BITS, HASH5>(input, position);
                            position += 2;
                            insert_length += 2;
                        }
                    }
                }
            }
        }

        self.apply_random_heuristics = apply_random_heuristics;
        Parse {
            commands,
            tail_start: insert_start,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct SearchResult {
    length: usize,
    length_code: usize,
    distance: usize,
    score: usize,
}

#[derive(Debug, Clone, Copy)]
struct SearchLimits {
    max_backward: usize,
    max_distance: usize,
    search_depth: usize,
}

#[derive(Debug)]
struct QualityFiveHasher {
    counts: Vec<u16>,
    buckets: Box<[MaybeUninit<u32>]>,
    // Q8–9 start with short rows and promote hot keys to full rings.
    starts: Vec<u32>,
    next_short: usize,
    next_ring: usize,
    dictionary: DictionarySearch,
    block_bits: u32,
    block_size: usize,
}

impl QualityFiveHasher {
    const MIN_DEEP_BITS: u32 = 7;
    const INLINE_SLOTS: usize = 8;

    fn new(quality: u8) -> Self {
        // Ring slots match the search depth; qualities 2..=4 hash five bytes
        // like upstream's quick hashers.
        let block_bits = match quality {
            6 => 5,
            7 => 6,
            8 => 7,
            9 => 8,
            2 => 2,
            3..=4 => 3,
            _ => DEFAULT_BLOCK_BITS,
        };
        let bucket_bits = if matches!(quality, 2..=4) {
            17
        } else {
            DEFAULT_BUCKET_BITS
        };
        let block_size = 1_usize << block_bits;
        let bucket_count = 1_usize << bucket_bits;
        // A 128- or 256-position ring per hash spreads the first writes
        // over 16–32 MiB. Pack infrequent keys together so fresh encoders
        // don't have to fault in the entire table for a short input.
        // Reserve offset zero for keys that have never been visited.
        let (starts, next_short) = if block_bits >= Self::MIN_DEEP_BITS {
            (vec![0; bucket_count], 1)
        } else {
            (Vec::new(), 0)
        };
        let next_ring = next_short + starts.len() * Self::INLINE_SLOTS;
        Self {
            counts: vec![0; bucket_count],
            buckets: Box::<[u32]>::new_uninit_slice(next_ring + bucket_count * block_size),
            starts,
            next_short,
            next_ring,
            dictionary: DictionarySearch::default(),
            block_bits,
            block_size,
        }
    }

    #[inline(always)]
    fn hash<const BUCKET_BITS: u32, const HASH5: bool>(
        &self,
        input: &[u8],
        position: usize,
    ) -> usize {
        if HASH5 {
            debug_assert!(position + 8 <= input.len());
            // SAFETY: quality 2..=4 parse margins keep eight bytes readable.
            let load =
                unsafe { std::ptr::read_unaligned(input.as_ptr().add(position).cast::<u64>()) }
                    .to_le();
            ((load << 24).wrapping_mul(HASH_MULTIPLIER_64) >> (64 - BUCKET_BITS)) as usize
        } else {
            let value = read_u32(input, position);
            (value.wrapping_mul(HASH_MULTIPLIER) >> (32 - BUCKET_BITS)) as usize
        }
    }

    fn prepare_rows(&mut self, length: usize) {
        // For small inputs, assign short rows in visit order to touch only
        // a few pages. For a full table's worth of input, initialize in
        // bulk instead. Never reassign rows after compaction or reset.
        if self.next_short == 1 && length >= self.starts.len() {
            for (key, start) in self.starts.iter_mut().enumerate() {
                *start = (1 + key * Self::INLINE_SLOTS) as u32;
            }
            self.next_short += self.starts.len() * Self::INLINE_SLOTS;
        }
    }

    #[inline(always)]
    fn prepare_row<const BLOCK_BITS: u32>(&mut self, key: usize, count: u16) -> usize {
        if BLOCK_BITS < Self::MIN_DEEP_BITS {
            return key << BLOCK_BITS;
        }
        let start = self.starts[key] as usize;
        if start == 0 {
            let short = self.next_short;
            self.next_short += Self::INLINE_SLOTS;
            self.starts[key] = short as u32;
            return short;
        }
        // Promotion survives reset and u16 count wrap. Each key can
        // claim at most one ring, so the preallocated tail always fits.
        if usize::from(count) == Self::INLINE_SLOTS && start < self.next_short {
            let ring = self.next_ring;
            self.buckets
                .copy_within(start..start + Self::INLINE_SLOTS, ring);
            self.starts[key] = ring as u32;
            self.next_ring += self.block_size;
            ring
        } else {
            start
        }
    }

    #[inline(always)]
    fn store_key<const BLOCK_BITS: u32>(&mut self, key: usize, position: usize) {
        let count = self.count_at(key);
        let block_mask = (1_usize << BLOCK_BITS) - 1;
        let start = self.prepare_row::<BLOCK_BITS>(key, count);
        self.buckets[start + (usize::from(count) & block_mask)].write(position as u32);
        self.increment_count(key, count);
    }

    #[inline(always)]
    fn store<const BUCKET_BITS: u32, const BLOCK_BITS: u32, const HASH5: bool>(
        &mut self,
        input: &[u8],
        position: usize,
    ) {
        let key = self.hash::<BUCKET_BITS, HASH5>(input, position);
        self.store_key::<BLOCK_BITS>(key, position);
    }

    #[inline(always)]
    fn store_range<const BUCKET_BITS: u32, const BLOCK_BITS: u32, const HASH5: bool>(
        &mut self,
        input: &[u8],
        start: usize,
        end: usize,
    ) {
        if HASH5 {
            let mut position = start;
            while position + 4 <= end {
                // SAFETY: callers bound the range by input.len() - 7, so a
                // group's eight-byte load covers hashes at offsets 0..=3.
                let load =
                    unsafe { std::ptr::read_unaligned(input.as_ptr().add(position).cast::<u64>()) }
                        .to_le();
                for offset in 0..4 {
                    let mixed = ((load >> (8 * offset)) << 24).wrapping_mul(HASH_MULTIPLIER_64);
                    let key = (mixed >> (64 - BUCKET_BITS)) as usize;
                    self.store_key::<BLOCK_BITS>(key, position + offset);
                }
                position += 4;
            }
            while position < end {
                self.store::<BUCKET_BITS, BLOCK_BITS, HASH5>(input, position);
                position += 1;
            }
        } else {
            for position in start..end {
                self.store::<BUCKET_BITS, BLOCK_BITS, HASH5>(input, position);
            }
        }
    }

    #[inline(always)]
    fn bucket_position(&self, offset: usize) -> usize {
        // SAFETY: a bucket slot is read only for indices below `counts[key]`.
        // Each count increment follows a write to the corresponding ring slot,
        // so every reachable slot has been initialized. If the u16 count wraps,
        // all ring slots have necessarily been written many times already.
        // prepare_row copies every initialized slot before the ninth
        // write and assigns disjoint in-bounds rings to promoted keys.
        unsafe { *self.buckets.get_unchecked(offset).assume_init_ref() as usize }
    }

    #[inline(always)]
    fn count_at(&self, key: usize) -> u16 {
        // SAFETY: the hash and counts table use the same 15- or 17-bit width.
        unsafe { *self.counts.get_unchecked(key) }
    }

    #[inline(always)]
    fn increment_count(&mut self, key: usize, count: u16) {
        // SAFETY: the hash and counts table use the same 15- or 17-bit width.
        unsafe {
            *self.counts.get_unchecked_mut(key) = count.wrapping_add(1);
        }
    }

    fn remap_positions(&mut self, dropped: usize) {
        for key in 0..self.counts.len() {
            let initialized = usize::from(self.counts[key]).min(self.block_size);
            let start = if self.starts.is_empty() {
                key << self.block_bits
            } else {
                self.starts[key] as usize
            };
            for slot in 0..initialized {
                let offset = start + slot;
                // SAFETY: `initialized` is min(count, BLOCK_SIZE), and every
                // slot below that bound has been written by `store` (the ring
                // wraps only after all BLOCK_SIZE slots are initialized).
                let position = unsafe { self.buckets[offset].assume_init_read() };
                let shifted = if position == NO_POSITION {
                    NO_POSITION
                } else {
                    (position as usize)
                        .checked_sub(dropped)
                        .map_or(NO_POSITION, |value| value as u32)
                };
                self.buckets[offset].write(shifted);
            }
        }
    }

    #[inline(always)]
    fn find_longest_match<
        const BUCKET_BITS: u32,
        const BLOCK_BITS: u32,
        const NUM_LAST_DISTANCES: usize,
        const HASH5: bool,
        const SEARCH_DEPTH: usize,
    >(
        &mut self,
        input: &[u8],
        recent_distances: [usize; 4],
        position: usize,
        max_length: usize,
        limits: SearchLimits,
    ) -> SearchResult {
        debug_assert_eq!(limits.search_depth, SEARCH_DEPTH);
        let key = self.hash::<BUCKET_BITS, HASH5>(input, position);
        let count = self.count_at(key);
        let usize_count = usize::from(count);
        let bucket_start = self.prepare_row::<BLOCK_BITS>(key, count);
        let mut best_length = 0_usize;
        let mut best_score = MIN_SCORE;
        let mut best_distance = 0_usize;

        macro_rules! check_recent_distance {
            ($index:expr, $backward:expr) => {{
                let backward = $backward;
                debug_assert!(limits.max_backward <= position);
                if backward != 0 && backward <= limits.max_backward {
                    let previous = position - backward;
                    // SAFETY: when the first side is false both indices lie
                    // before `position + max_length`, within `input`.
                    if best_length >= max_length
                        || unsafe {
                            *input.get_unchecked(position + best_length)
                                == *input.get_unchecked(previous + best_length)
                        }
                    {
                        let length = match_length(input, previous, position, max_length);
                        if length >= 3 || (length == 2 && $index < 2) {
                            let mut score = score_using_last_distance(length);
                            if best_score < score {
                                if $index != 0 {
                                    score = score.saturating_sub(last_distance_penalty($index));
                                }
                                if best_score < score {
                                    best_score = score;
                                    best_length = length;
                                    best_distance = backward;
                                }
                            }
                        }
                    }
                }
            }};
        }

        if NUM_LAST_DISTANCES == 4 {
            check_recent_distance!(0, recent_distances[0]);
            check_recent_distance!(1, recent_distances[1]);
            check_recent_distance!(2, recent_distances[2]);
            check_recent_distance!(3, recent_distances[3]);
        } else {
            let mut probes = [0_usize; MAX_RECENT_DISTANCES];
            probes[..4].copy_from_slice(&recent_distances);
            let last = recent_distances[0];
            probes[4] = last.wrapping_sub(1);
            probes[5] = last.wrapping_add(1);
            probes[6] = last.wrapping_sub(2);
            probes[7] = last.wrapping_add(2);
            probes[8] = last.wrapping_sub(3);
            probes[9] = last.wrapping_add(3);
            if NUM_LAST_DISTANCES > 10 {
                let second = recent_distances[1];
                probes[10] = second.wrapping_sub(1);
                probes[11] = second.wrapping_add(1);
                probes[12] = second.wrapping_sub(2);
                probes[13] = second.wrapping_add(2);
                probes[14] = second.wrapping_sub(3);
                probes[15] = second.wrapping_add(3);
            }
            for (index, &probe) in probes.iter().take(NUM_LAST_DISTANCES).enumerate() {
                check_recent_distance!(index, probe);
            }
        }

        let block_mask = (1_usize << BLOCK_BITS) - 1;
        let oldest = usize_count.saturating_sub(SEARCH_DEPTH.min(1_usize << BLOCK_BITS));
        for index in (oldest..usize_count).rev() {
            let previous = self.bucket_position(bucket_start + (index & block_mask));
            if previous == NO_POSITION as usize {
                continue;
            }
            debug_assert!(previous < position);
            let backward = position - previous;
            if backward > limits.max_backward {
                break;
            }

            let comparison_length = best_length.max(3);
            let length = if HASH5 && comparison_length == 3 {
                let length = quick_match_length(input, previous, position, max_length);
                if length < 4 {
                    continue;
                }
                length
            } else {
                if comparison_length < max_length {
                    let compare_at = comparison_length - 3;
                    if read_u32(input, position + compare_at)
                        != read_u32(input, previous + compare_at)
                    {
                        continue;
                    }
                }
                match_length(input, previous, position, max_length)
            };
            if length >= 4 {
                let score = backward_reference_score(length, backward);
                if best_score < score {
                    best_score = score;
                    best_length = length;
                    best_distance = backward;
                }
            }
        }

        let offset = bucket_start + (usize_count & block_mask);
        self.buckets[offset].write(position as u32);
        self.increment_count(key, count);

        let mut result = SearchResult {
            length: best_length,
            length_code: best_length,
            distance: best_distance,
            score: best_score,
        };
        if best_score == MIN_SCORE
            && let Some(found) = self.dictionary.find(
                input,
                position,
                max_length,
                limits.max_backward,
                limits.max_distance,
                MIN_SCORE,
            )
        {
            result = SearchResult {
                length: found.length,
                length_code: found.length_code,
                distance: found.distance,
                score: found.score,
            };
        }
        result
    }
}

#[inline(always)]
fn read_u32(input: &[u8], position: usize) -> u32 {
    debug_assert!(
        position
            .checked_add(4)
            .is_some_and(|end| end <= input.len())
    );
    // SAFETY: all callers ensure that four bytes starting at `position` are
    // within `input`; `read_unaligned` does not require pointer alignment.
    unsafe { std::ptr::read_unaligned(input.as_ptr().add(position).cast::<u32>()).to_le() }
}

/// Match length with the first eight bytes loaded once; only valid for the
/// hash5 parser, whose lookahead margin keeps both starts eight bytes clear.
#[inline(always)]
fn quick_match_length(input: &[u8], previous: usize, position: usize, max_length: usize) -> usize {
    debug_assert!(max_length >= 8);
    // SAFETY: both positions have eight readable bytes and `previous < position`.
    let left =
        unsafe { std::ptr::read_unaligned(input.as_ptr().add(previous).cast::<u64>()) }.to_le();
    let right =
        unsafe { std::ptr::read_unaligned(input.as_ptr().add(position).cast::<u64>()) }.to_le();
    let difference = left ^ right;
    if difference != 0 {
        return (difference.trailing_zeros() as usize) >> 3;
    }
    if max_length <= 8 {
        return max_length;
    }
    8 + match_length(input, previous + 8, position + 8, max_length - 8)
}

#[inline(always)]
pub(super) fn backward_reference_score(copy_length: usize, distance: usize) -> usize {
    SCORE_BASE + LITERAL_BYTE_SCORE * copy_length
        - DISTANCE_BIT_PENALTY * log2_floor_nonzero(distance)
}

#[inline(always)]
fn score_using_last_distance(copy_length: usize) -> usize {
    SCORE_BASE + LITERAL_BYTE_SCORE * copy_length + 15
}

#[inline(always)]
fn last_distance_penalty(short_code: usize) -> usize {
    39 + ((0x1ca10_usize >> (short_code & 0xe)) & 0xe)
}

#[inline(always)]
fn log2_floor_nonzero(value: usize) -> usize {
    debug_assert!(value != 0);
    usize::BITS as usize - 1 - value.leading_zeros() as usize
}

#[cfg(test)]
mod tests {
    use super::{
        MatchFinder, QualityFiveHasher, backward_reference_score, match_length,
        score_using_last_distance,
    };
    use crate::encode::{DEFAULT_WINDOW_BITS, EncoderConfig};

    fn default_finder() -> MatchFinder {
        MatchFinder::new(
            EncoderConfig::new(DEFAULT_WINDOW_BITS, 5, crate::EncoderMode::Generic).unwrap(),
        )
    }

    #[test]
    fn quick_parser_delays_a_short_hit_for_the_last_distance() {
        // The first XabcX offers a five-byte copy at offset 10. One
        // literal later, the initial distance of four reaches the end.
        let input = b"XabcXz!abcXabcXabcXabcXabcXabcX";
        for quality in [3, 4] {
            let config =
                EncoderConfig::new(DEFAULT_WINDOW_BITS, quality, crate::EncoderMode::Generic)
                    .unwrap();
            let parse = MatchFinder::new(config).parse_chunk(input, 0);
            assert_eq!(parse.commands.len(), 1);
            let cmd = parse.commands[0];
            assert_eq!(cmd.insert_length, 11);
            assert_eq!(cmd.distance_code, 0);
            assert_eq!(cmd.copy_length_code as usize, input.len() - 11);
        }
    }

    #[test]
    fn short_rows_are_disjoint_across_input_sizes() {
        for length in [100, 1 << 16] {
            let mut hasher = QualityFiveHasher::new(9);
            hasher.prepare_rows(length);
            let last = hasher.starts.len() - 1;
            hasher.store_key::<8>(last, 17);
            let start = hasher.starts[last] as usize;
            assert_eq!(start, if length == 100 { 1 } else { 1 + last * 8 });
            hasher.prepare_rows(1 << 16);
            for key in 0..last {
                hasher.store_key::<8>(key, key);
            }
            assert_eq!(hasher.next_short, hasher.next_ring);
            assert_eq!(hasher.bucket_position(hasher.starts[last] as usize), 17);
        }
    }

    #[test]
    fn deep_rows_survive_promotion_compaction_and_reuse() {
        check_deep_rows::<7>(8);
        check_deep_rows::<8>(9);
    }

    fn check_deep_rows<const BITS: u32>(quality: u8) {
        let mut hasher = QualityFiveHasher::new(quality);
        let first_ring = hasher.next_ring;
        for pos in 0..9 {
            hasher.store_key::<BITS>(0, pos + 100);
            if pos < 8 {
                hasher.store_key::<BITS>(1, pos + 200);
            }
        }
        assert_eq!(hasher.starts[0] as usize, first_ring);
        hasher.remap_positions(100);
        hasher.store_key::<BITS>(1, 108);
        for key in 0..2 {
            let start = hasher.starts[key] as usize;
            for slot in 0..9 {
                assert_eq!(hasher.bucket_position(start + slot), key * 100 + slot);
            }
        }
        let next = hasher.next_ring;
        hasher.counts.fill(0);
        for pos in 0..=usize::from(u16::MAX) + 9 {
            hasher.store_key::<BITS>(0, pos);
        }
        assert_eq!(hasher.next_ring, next);
        assert_eq!(hasher.bucket_position(first_ring + 8), 65536 + 8);
    }

    #[test]
    fn q5_hasher_keeps_most_recent_positions() {
        let input = vec![b'a'; 64];
        let mut hasher = QualityFiveHasher::new(5);
        for position in 0..20 {
            hasher.store::<15, 4, false>(&input, position);
        }

        let key = hasher.hash::<15, false>(&input, 0);
        let start = key << hasher.block_bits;
        let mut positions = (0..hasher.block_size)
            .map(|offset| hasher.bucket_position(start + offset) as u32)
            .collect::<Vec<_>>();
        positions.sort_unstable();
        let oldest = 20_u32 - hasher.block_size as u32;
        assert_eq!(positions, (oldest..20).collect::<Vec<_>>());
    }

    #[test]
    fn last_distance_gets_reference_score_bonus() {
        assert!(score_using_last_distance(8) > backward_reference_score(8, 4));
    }

    #[test]
    fn match_length_finds_difference_inside_word() {
        let input = b"abcdefghabcxefgh";
        assert_eq!(match_length(input, 0, 8, 8), 3);
    }

    #[test]
    fn initial_last_distance_is_encoded_implicitly() {
        let parse = default_finder().parse_chunk(b"abcdabcdabcd", 0);
        let first = parse.commands[0];
        assert_eq!(first.insert_length, 4);
        assert_eq!(first.distance_code, 0);
        assert_eq!(first.copy_length_code, 8);
        assert_eq!(parse.tail_start, 12);
    }

    #[test]
    fn dictionary_match_keeps_reference_length_code() {
        let parse = default_finder().parse_chunk(b"time and more", 0);
        let first = parse.commands[0];
        assert_eq!(first.insert_length, 0);
        assert_eq!(first.copy_length_code, 4);
        assert!(first.distance_code >= 16);
    }

    #[test]
    fn incompressible_input_remains_literal_tail() {
        let parse = default_finder().parse_chunk(b"abcdefghijklmno", 0);
        assert!(parse.commands.is_empty());
        assert_eq!(parse.tail_start, 0);
    }
}
