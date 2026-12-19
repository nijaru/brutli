//! Cache the wide pass's match lists while discovering the narrow pass's.
//! Only history and dictionary matches are shared: short distance codes and
//! command costs depend on the path through the parser and must be repriced.

use super::{EncoderConfig, HORIZON, Pass, TreeMatch};
use crate::encode::hash_tree::{HashTree, STORE_LOOKAHEAD, scan_short};

const NARROW: usize = 16;
const WIDE: usize = 64;

pub(super) enum Discovery<'a> {
    Search {
        tree: HashTree,
        scan: usize,
        recording: &'a mut Option<MatchCache>,
    },
    Replay {
        counts: std::slice::Iter<'a, u8>,
        entries: &'a [u64],
        decoded: Vec<TreeMatch>,
    },
}

impl<'a> Discovery<'a> {
    pub(super) fn new(
        input: &[u8],
        start: usize,
        config: EncoderConfig,
        pass: Pass,
        cache: &'a mut Option<MatchCache>,
    ) -> Self {
        if let Some(saved) = cache {
            debug_assert!(matches!(pass, Pass::Refine));
            return Self::Replay {
                counts: saved.counts.iter(),
                entries: &saved.entries,
                decoded: Vec::new(),
            };
        }
        // Only single-horizon q11 chunks can record. Larger chunks keep
        // streaming discovery rather than retaining matches across horizons.
        if config.quality() == 11 && matches!(pass, Pass::Initial) && input.len() - start <= HORIZON
        {
            *cache = Some(MatchCache::default());
        }
        let window = config.max_backward_distance();
        let mut tree = HashTree::new(config.window_bits(), input.len());
        tree.store_range(
            input,
            start.saturating_sub(window),
            start.min(input.len().saturating_sub(STORE_LOOKAHEAD - 1)),
            window,
        );
        let scan = if matches!(pass, Pass::Refine) {
            WIDE
        } else {
            NARROW
        };
        Self::Search {
            tree,
            scan,
            recording: cache,
        }
    }

    // Skip long periodic runs identically during discovery and replay.
    pub(super) fn advance(
        &mut self,
        input: &[u8],
        position: usize,
        longest: usize,
        window: usize,
    ) -> usize {
        if longest < STORE_LOOKAHEAD {
            return 1;
        }
        if let Self::Search { tree, .. } = self {
            let store_end = input.len().saturating_sub(STORE_LOOKAHEAD - 1);
            tree.store_range(
                input,
                position + 1,
                (position + longest).min(store_end),
                window,
            );
        }
        longest
    }

    pub(super) fn find(
        &mut self,
        input: &[u8],
        position: usize,
        limit: usize,
        backward: usize,
        max_distance: usize,
    ) -> &[TreeMatch] {
        match self {
            Self::Search {
                tree,
                scan,
                recording,
            } => {
                let found =
                    tree.find_all_matches(input, position, limit, backward, max_distance, *scan);
                if let Some(cache) = recording
                    && !cache.record(input, position, limit, backward, found)
                {
                    **recording = None;
                }
                found.0
            }
            Self::Replay {
                counts,
                entries,
                decoded,
            } => {
                let count = *counts.next().expect("one row per search position");
                let (row, rest) = entries.split_at(usize::from(count));
                *entries = rest;
                decoded.clear();
                decoded.extend(row.iter().map(|&bits| TreeMatch {
                    distance: (bits >> 32) as usize,
                    length: (bits as u32 >> 5) as usize,
                    length_code: (bits & 31) as usize,
                }));
                decoded
            }
        }
    }
}

// Limit the packed payload to 4 MiB, plus one count byte per visited position.
const MAX_ENTRIES: usize = (4 << 20) / size_of::<u64>();

#[derive(Default)]
pub(in crate::encode) struct MatchCache {
    counts: Vec<u8>,
    entries: Vec<u64>,
    extension: Vec<TreeMatch>,
}

impl MatchCache {
    /// Return false if subsequent positions could differ between passes or
    /// recording would exceed the budget. The caller discards the whole cache.
    fn record(
        &mut self,
        input: &[u8],
        position: usize,
        limit: usize,
        backward: usize,
        (matches, short_count): (&[TreeMatch], usize),
    ) -> bool {
        let (short, mut rest) = matches.split_at(short_count);
        let best = short.last().map_or(1, |m| m.length);
        self.extension.clear();
        // Both scans stop at the first match longer than two. Otherwise the
        // wide scan examines another 48 bytes before entering the same tree.
        if best <= 2 && best < limit && backward > NARROW {
            let wide = scan_short(
                input,
                position,
                limit,
                position - WIDE.min(backward)..position - NARROW,
                best,
                &mut self.extension,
            );
            // A longer skip or a full match that bypasses tree insertion can
            // change future tree state. Never replay across such a divergence.
            if wide >= STORE_LOOKAHEAD
                && (wide == limit || matches.last().is_none_or(|m| m.length < wide))
            {
                return false;
            }
            // Tree traversal is independent of the starting length. Both the
            // tree and dictionary only report strictly longer matches.
            while rest.first().is_some_and(|m| m.length <= wide) {
                rest = &rest[1..];
            }
        }
        let count = short.len() + self.extension.len() + rest.len();
        if self.entries.len() + count > MAX_ENTRIES {
            return false;
        }
        self.counts
            .push(u8::try_from(count).expect("bounded tree depth and dictionary lengths"));
        for m in short.iter().chain(&self.extension).chain(rest) {
            // Distances fit in 32 bits, lengths in 27, dictionary codes in 5.
            debug_assert!(
                m.distance <= u32::MAX as usize && m.length < 1 << 27 && m.length_code < 32
            );
            self.entries.push(
                ((m.distance as u64) << 32) | ((m.length as u64) << 5) | m.length_code as u64,
            );
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walk(
        input: &[u8],
        start: usize,
        config: EncoderConfig,
        pass: Pass,
        saved: &mut Option<MatchCache>,
    ) -> Vec<(usize, Vec<TreeMatch>)> {
        let mut discovery = Discovery::new(input, start, config, pass, saved);
        let mut rows = Vec::new();
        let mut pos = start;
        let window = config.max_backward_distance();
        while pos + 2 <= input.len() {
            let matches = discovery.find(
                input,
                pos,
                input.len() - pos,
                pos.min(window),
                config.max_distance(),
            );
            rows.push((pos, matches.to_vec()));
            let longest = matches.last().map_or(0, |m| m.length);
            pos += discovery.advance(input, pos, longest, window);
        }
        rows
    }

    #[test]
    fn replay_matches_fresh_wide_search_at_every_visited_position() {
        let config = EncoderConfig::new(10, 11, crate::EncoderMode::Generic).unwrap();
        let mut input = Vec::new();
        for i in 0..128_u8 {
            input.extend_from_slice(b"time and information. time at ");
            input.push(i);
            input.extend_from_slice(b"timely development and compression");
        }
        input.extend_from_within(0..512);
        input.extend_from_slice(b"end");
        for start in [0, 91, 1025] {
            let mut cache = None;
            let narrow = walk(&input, start, config, Pass::Initial, &mut cache);
            assert!(cache.is_some());
            let fresh = walk(&input, start, config, Pass::Refine, &mut None);
            assert!(narrow != fresh, "the wider scan must change some rows");
            assert!(
                fresh
                    .iter()
                    .any(|(_, row)| row.iter().any(|m| m.length_code != 0))
            );
            for _ in 0..2 {
                let replay = walk(&input, start, config, Pass::Refine, &mut cache);
                assert_eq!(replay.len(), fresh.len());
                for (actual, expected) in replay.iter().zip(&fresh) {
                    assert_eq!(actual, expected);
                }
            }
        }
    }

    #[test]
    fn keeps_large_inputs_and_over_budget_searches_uncached() {
        let config = EncoderConfig::new(10, 11, crate::EncoderMode::Generic).unwrap();
        let input = vec![b'a'; HORIZON + 1];
        let mut cache = None;
        walk(&input, 0, config, Pass::Initial, &mut cache);
        assert!(cache.is_none());

        let mut full = MatchCache {
            entries: vec![0; MAX_ENTRIES],
            ..MatchCache::default()
        };
        let row = [TreeMatch::lz77(1, 3)];
        assert!(!full.record(&input, 1, 3, 1, (&row, 1)));
        assert!(full.counts.is_empty());
    }

    #[test]
    fn discards_recording_if_the_wide_scan_can_change_tree_history() {
        let config = EncoderConfig::new(10, 11, crate::EncoderMode::Generic).unwrap();
        let input = (0..32_u8).collect::<Vec<_>>().repeat(10);
        let mut cache = None;
        walk(&input, 0, config, Pass::Initial, &mut cache);
        assert!(cache.is_none());
        assert_eq!(
            walk(&input, 0, config, Pass::Refine, &mut cache),
            walk(&input, 0, config, Pass::Refine, &mut None)
        );
    }
}
