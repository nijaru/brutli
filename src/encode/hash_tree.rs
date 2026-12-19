//! Binary-tree match discovery for the high-quality parser. Each four-byte
//! hash indexes a lexicographically ordered tree, with newer positions nearer
//! its root. Child links wrap at the window size. Rebuild from the retained
//! window at each metablock so compaction never invalidates live positions.

use super::match_length;
use super::static_dictionary::DictionarySearch;

/// Upstream H10 parameters: BUCKET_BITS 17, MAX_TREE_SEARCH_DEPTH 64,
/// MAX_TREE_COMP_LENGTH 128.
const BUCKET_BITS: u32 = 17;
const BUCKET_COUNT: usize = 1 << BUCKET_BITS;
const MAX_TREE_SEARCH_DEPTH: usize = 64;
const MAX_TREE_COMP_LENGTH: usize = 128;

/// The longest sequence the tree compares (upstream `StoreLookahead`).
pub(super) const STORE_LOOKAHEAD: usize = MAX_TREE_COMP_LENGTH;

/// Upstream `kHashMul32`.
const HASH_MULTIPLIER: u32 = 0x1e35_a7bd;

/// Outside the range of valid indices for a u32-sized input.
const INVALID_POSITION: u32 = u32::MAX;

/// A found backward reference (upstream `BackwardMatch`: distance and
/// length; dictionary matches carry a distinct length code).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TreeMatch {
    pub(super) distance: usize,
    pub(super) length: usize,
    /// Zero for LZ77 matches; dictionary matches carry their word-length
    /// code (upstream `length_and_code & 31`).
    pub(super) length_code: usize,
}

impl TreeMatch {
    pub(super) const fn lz77(distance: usize, length: usize) -> Self {
        Self {
            distance,
            length,
            length_code: 0,
        }
    }

    const fn dictionary(distance: usize, length: usize, length_code: usize) -> Self {
        Self {
            distance,
            length,
            length_code,
        }
    }

    /// Upstream `BackwardMatchLengthCode`: the dictionary length code when
    /// present, otherwise the match length itself.
    pub(super) const fn effective_length_code(self) -> usize {
        if self.length_code != 0 {
            self.length_code
        } else {
            self.length
        }
    }
}

/// Marks the high bit of each byte equal to `byte` in `word`.
#[inline(always)]
fn matching_byte_mask(word: u64, byte: u8) -> u64 {
    let value = word ^ u64::from(byte).wrapping_mul(0x0101_0101_0101_0101);
    value.wrapping_sub(0x0101_0101_0101_0101) & !value & 0x8080_8080_8080_8080
}

/// Scan candidate positions from nearest to farthest.
pub(super) fn scan_short(
    input: &[u8],
    position: usize,
    max_length: usize,
    positions: std::ops::Range<usize>,
    mut best_len: usize,
    matches: &mut Vec<TreeMatch>,
) -> usize {
    // Short matches: scan backwards for 2..=3-byte matches close to the
    // current position (upstream's best_len <= 2 loop). Check eight
    // starting positions per word when the slice permits.
    let stop = positions.start;
    let first = input[position];
    let second = input[position + 1];
    let mut scan_end = positions.end;
    'short_scan: while scan_end > stop {
        if scan_end - stop >= 8 && scan_end < input.len() {
            let base = scan_end - 8;
            let word0 = u64::from_le_bytes(
                input[base..base + 8]
                    .try_into()
                    .expect("word scan reads eight bytes"),
            );
            let word1 = u64::from_le_bytes(
                input[base + 1..base + 9]
                    .try_into()
                    .expect("word scan reads eight bytes"),
            );
            let mut hits = matching_byte_mask(word0, first) & matching_byte_mask(word1, second);
            while hits != 0 {
                let bit = 63 - hits.leading_zeros();
                hits &= !(1_u64 << bit);
                let scan = base + (bit >> 3) as usize;
                let backward = position - scan;
                let len = match_length(input, scan, position, max_length);
                if len > best_len {
                    best_len = len;
                    matches.push(TreeMatch::lz77(backward, len));
                    if len > 2 {
                        break 'short_scan;
                    }
                }
            }
            scan_end = base;
            continue;
        }
        scan_end -= 1;
        if input[scan_end] != first || input[scan_end + 1] != second {
            continue;
        }
        let backward = position - scan_end;
        let len = match_length(input, scan_end, position, max_length);
        if len > best_len {
            best_len = len;
            matches.push(TreeMatch::lz77(backward, len));
            if len > 2 {
                break 'short_scan;
            }
        }
    }

    best_len
}

/// The binary-tree hasher (upstream `HashToBinaryTree`).
#[derive(Debug)]
pub(super) struct HashTree {
    /// Bucket roots: the most recent position with each 4-byte hash.
    buckets: Vec<u32>,
    /// Left/right children of each position, indexed `2 * (pos & mask)`.
    forest: Box<[u32]>,
    window_mask: usize,
    dictionary: DictionarySearch,
    matches: Vec<TreeMatch>,
}

impl HashTree {
    pub(super) fn new(window_bits: u8, input_len: usize) -> Self {
        let max_window = 1_usize << window_bits;
        let (capacity, window_mask) = if input_len <= max_window {
            (input_len.max(1), usize::MAX)
        } else {
            (max_window, max_window - 1)
        };
        Self {
            buckets: vec![INVALID_POSITION; BUCKET_COUNT],
            forest: vec![0_u32; 2 * capacity].into_boxed_slice(),
            window_mask,
            dictionary: DictionarySearch::default(),
            matches: Vec::new(),
        }
    }

    fn hash4(input: &[u8], position: usize) -> usize {
        let value = u32::from_le_bytes(
            input[position..position + 4]
                .try_into()
                .expect("tree hash reads four bytes"),
        );
        value.wrapping_mul(HASH_MULTIPLIER) as usize >> (32 - BUCKET_BITS)
    }

    fn left_index(&self, position: usize) -> usize {
        2 * (position & self.window_mask)
    }

    fn right_index(&self, position: usize) -> usize {
        2 * (position & self.window_mask) + 1
    }

    /// Stores the hash of the 4 bytes at `position` and finds every distinct
    /// match length in the bucket's tree, re-rooting the tree at `position`
    /// (upstream `StoreAndFindMatches`). Must be called with increasing
    /// positions. `max_length` is the bytes available from `position`; when
    /// fewer than a full comparison window remain, the bucket is searched
    /// without re-rooting (the final sort order of an incomplete sequence
    /// is unknowable).
    ///
    /// Returns the appended matches; `best_len` starts at the caller's
    /// current best so only strictly longer matches are recorded.
    #[inline(always)]
    fn store_and_find(
        &mut self,
        input: &[u8],
        position: usize,
        max_length: usize,
        max_backward: usize,
        best_len: &mut usize,
        matches: &mut Vec<TreeMatch>,
    ) {
        let key = Self::hash4(input, position);
        let should_reroot = max_length >= MAX_TREE_COMP_LENGTH;
        let mut prev = self.buckets[key] as usize;
        let mut node_left = self.left_index(position);
        let mut node_right = self.right_index(position);
        let mut best_len_left = 0_usize;
        let mut best_len_right = 0_usize;
        let invalid = INVALID_POSITION;

        if should_reroot {
            self.buckets[key] = position as u32;
        }

        let mut depth_remaining = MAX_TREE_SEARCH_DEPTH;
        loop {
            // A tree entry always points strictly backwards; anything else
            // is the invalid sentinel (or a wrapped position outside the
            // window), which ends the walk exactly as upstream's backward
            // check does.
            let Some(backward) = position.checked_sub(prev) else {
                if should_reroot {
                    self.forest[node_left] = invalid;
                    self.forest[node_right] = invalid;
                }
                break;
            };
            if depth_remaining == 0 || backward == 0 || backward > max_backward {
                if should_reroot {
                    self.forest[node_left] = invalid;
                    self.forest[node_right] = invalid;
                }
                break;
            }

            let current = best_len_left.min(best_len_right);
            let max_comp_len = max_length.min(MAX_TREE_COMP_LENGTH);
            let len = current
                + match_length(
                    input,
                    prev + current,
                    position + current,
                    max_length - current,
                );
            if len > *best_len {
                *best_len = len;
                matches.push(TreeMatch::lz77(backward, len));
            }
            if len >= max_comp_len {
                if should_reroot {
                    self.forest[node_left] = self.forest[self.left_index(prev)];
                    self.forest[node_right] = self.forest[self.right_index(prev)];
                }
                break;
            }
            if input[position + len] > input[prev + len] {
                best_len_left = len;
                if should_reroot {
                    self.forest[node_left] = prev as u32;
                }
                node_left = self.right_index(prev);
                prev = self.forest[node_left] as usize;
            } else {
                best_len_right = len;
                if should_reroot {
                    self.forest[node_right] = prev as u32;
                }
                node_right = self.left_index(prev);
                prev = self.forest[node_right] as usize;
            }
            depth_remaining -= 1;
        }
    }

    /// Finds all backward matches at `position` (upstream `FindAllMatches`
    /// for H10): the short-match scan for lengths 2..=3 within 16 (64 for
    /// the HQ quality) bytes back, the tree matches, and the static
    /// dictionary through the full transform space. Returns matches sorted
    /// by increasing length and the count contributed by the short scan.
    #[inline(always)]
    pub(super) fn find_all_matches(
        &mut self,
        input: &[u8],
        position: usize,
        max_length: usize,
        max_backward: usize,
        max_distance: usize,
        short_match_max_backward: usize,
    ) -> (&[TreeMatch], usize) {
        // Reuse the discovery buffer at every position, including across
        // calls to store_and_find, which also mutates the tree.
        let mut matches = std::mem::take(&mut self.matches);
        matches.clear();
        let mut best_len = scan_short(
            input,
            position,
            max_length,
            position.saturating_sub(short_match_max_backward.min(max_backward))..position,
            1,
            &mut matches,
        );
        let short_count = matches.len();

        // Tree matches, if any comparison window remains.
        if best_len < max_length && position + 4 <= input.len() {
            self.store_and_find(
                input,
                position,
                max_length,
                max_backward,
                &mut best_len,
                &mut matches,
            );
        }

        // Static dictionary through the full transform space. Upstream
        // passes minlen = max(4, best_len + 1): both as the omit-last ladder
        // bound and as the collection filter, so dictionary matches never
        // shadow the tree's longer matches or duplicate its lengths.
        if best_len < max_length {
            let minlen = (best_len + 1).max(4);
            self.dictionary.find_all_each(
                input,
                position,
                minlen,
                max_length,
                max_backward,
                max_distance,
                |m| {
                    matches.push(TreeMatch::dictionary(m.distance, m.length, m.length_code));
                },
            );
        }

        self.matches = matches;
        (&self.matches, short_count)
    }

    /// Stores the hash at `position` without returning matches (upstream
    /// `Store`): used for copy tails and skipped spans. The caller must
    /// guarantee `MAX_TREE_COMP_LENGTH` readable bytes at `position`
    /// (upstream's `store_end` discipline), since the tree must compare the
    /// full sequence window to know its final sort position.
    pub(super) fn store(&mut self, input: &[u8], position: usize, max_backward: usize) {
        debug_assert!(
            position + MAX_TREE_COMP_LENGTH <= input.len(),
            "tree stores need a full comparison window"
        );
        let mut best_len = usize::MAX;
        self.store_and_find(
            input,
            position,
            MAX_TREE_COMP_LENGTH,
            max_backward,
            &mut best_len,
            &mut Vec::new(),
        );
    }

    /// Stores positions `[start, end)` (upstream `StoreRange`, with its
    /// stride-8 fast path for long ranges).
    pub(super) fn store_range(
        &mut self,
        input: &[u8],
        start: usize,
        end: usize,
        max_backward: usize,
    ) {
        if start + 63 <= end {
            let mut cursor = start;
            let fast_end = end - 63;
            while cursor < fast_end {
                self.store(input, cursor, max_backward);
                cursor += 8;
            }
            for position in (end - 63).max(start)..end {
                self.store(input, position, max_backward);
            }
        } else {
            for position in start..end {
                self.store(input, position, max_backward);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{HashTree, MAX_TREE_COMP_LENGTH, TreeMatch};

    fn window_bits() -> u8 {
        16
    }

    /// A test input padded so `store_range` has a full comparison window at
    /// every stored position (the upstream `store_end` discipline).
    fn padded(body: &[u8]) -> Vec<u8> {
        let mut input = body.to_vec();
        input.resize(body.len() + MAX_TREE_COMP_LENGTH - 1, 0);
        input
    }

    #[test]
    fn tree_finds_matches_in_increasing_length_order() {
        // "alpha beta " repeats: the tree must report the 11-byte match and
        // any shorter prefixes in strictly increasing length order.
        let input = padded(b"alpha beta gamma alpha beta delta");
        let mut tree = HashTree::new(window_bits(), input.len());
        tree.store_range(&input, 0, 17, (1 << 16) - 16);

        let (matches, _) = tree.find_all_matches(
            &input,
            17,
            input.len() - 17,
            (1 << 16) - 16, // the WBITS 16 backward limit
            usize::MAX,
            16,
        );
        assert!(!matches.is_empty(), "expected a match at the repeat");
        for pair in matches.windows(2) {
            assert!(
                pair[0].length < pair[1].length,
                "matches must be strictly increasing in length: {matches:?}"
            );
        }
        assert!(matches.iter().any(|m| m.length == 11 && m.distance == 17));
    }

    #[test]
    fn tree_matches_respect_backward_limit() {
        let input = padded(b"alpha beta gamma alpha beta delta");
        let mut tree = HashTree::new(window_bits(), input.len());
        tree.store_range(&input, 0, 17, (1 << 16) - 16);

        // The 11-byte match sits at distance 17: within the WBITS 16
        // window it must appear; beyond a 4-byte window it must not.
        // Dictionary matches are suppressed to isolate the LZ77 check.
        let (far, _) = tree.find_all_matches(&input, 17, input.len() - 17, (1 << 16) - 16, 0, 0);
        assert!(
            far.iter().any(|m| m.distance == 17),
            "the distance-17 match must appear within the window"
        );

        let (near, _) = tree.find_all_matches(
            &input,
            17,
            input.len() - 17,
            4, // window smaller than the distance to the first "alpha"
            0,
            0,
        );
        assert!(
            near.iter().all(|m| m.distance <= 4),
            "distances must respect the backward limit: {near:?}"
        );
        assert!(!near.iter().any(|m| m.length == 11));
    }

    #[test]
    fn tree_finds_dictionary_matches() {
        // "time and more" starts with the dictionary word "time"; the
        // dictionary ladder must surface a length-4 match with a wire
        // distance beyond the LZ77 window.
        let max_backward = (1_usize << 22) - 16;
        let input = padded(b"time and more of it. ");
        let mut tree = HashTree::new(window_bits(), input.len());
        let (matches, _) = tree.find_all_matches(
            &input,
            0,
            input.len(),
            max_backward, // no LZ77 history: only dictionary matches appear
            0x3ff_fffc,
            0,
        );
        let dict: Vec<&TreeMatch> = matches
            .iter()
            .filter(|m| m.distance > max_backward)
            .collect();
        assert!(
            dict.iter().any(|m| m.length == 4),
            "expected the dictionary word 'time': {matches:?}"
        );
        for m in dict {
            assert!(m.length_code != 0, "dictionary matches carry a length code");
            assert!(m.distance <= 0x3ff_fffc);
        }
    }
}
