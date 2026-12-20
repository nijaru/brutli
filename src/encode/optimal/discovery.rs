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
        entries: std::slice::Iter<'a, u32>,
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
                entries: saved.entries.iter(),
                decoded: Vec::new(),
            };
        }
        // Replay follows the same horizon boundaries as discovery.
        if config.quality() == 11
            && matches!(pass, Pass::Initial)
            && input.len() - start <= MAX_INPUT
        {
            let length = input.len() - start;
            *cache = Some(MatchCache {
                counts: Vec::with_capacity(length),
                // Estimate two words per byte. Starting at a power of two
                // keeps geometric growth within the hard word budget.
                entries: Vec::with_capacity((2 * length).next_power_of_two().min(MAX_ENTRIES)),
                extension: Vec::new(),
            });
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
                decoded.clear();
                for _ in 0..count {
                    let &word = entries.next().expect("recorded match");
                    let distance = (word >> 6) as usize;
                    let length = (word & 63) as usize;
                    decoded.push(if length != 0 {
                        TreeMatch::lz77(distance, length)
                    } else {
                        let &extra = entries.next().expect("extended match");
                        TreeMatch {
                            distance,
                            length: (extra >> 5) as usize,
                            length_code: (extra & 31) as usize,
                        }
                    });
                }
                decoded
            }
        }
    }
}

// Repetitive chunks can cover many horizons with few visited positions.
// Bound counts separately (2 MiB) without growing the 8 MiB match budget.
const MAX_INPUT: usize = 8 * HORIZON;
const MAX_ENTRIES: usize = (8 << 20) / size_of::<u32>();

#[derive(Default)]
pub(in crate::encode) struct MatchCache {
    counts: Vec<u8>,
    entries: Vec<u32>,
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
        if self.entries.len() + 2 * count > MAX_ENTRIES {
            return false;
        }
        self.counts
            .push(u8::try_from(count).expect("bounded tree depth and dictionary lengths"));
        for m in short.iter().chain(&self.extension).chain(rest) {
            // Distance codes fit in 26 bits.
            // Length zero escapes to a second word for long or transformed copies.
            debug_assert!(m.distance < 1 << 26 && m.length < 1 << 27 && m.length_code < 32);
            let distance = (m.distance as u32) << 6;
            if m.length_code == 0 && m.length < 64 {
                self.entries.push(distance | m.length as u32);
            } else {
                self.entries.push(distance);
                self.entries
                    .push(((m.length as u32) << 5) | m.length_code as u32);
            }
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
        let window = config.max_backward_distance();
        for base in (start..input.len()).step_by(HORIZON) {
            let end = (base + HORIZON).min(input.len());
            let mut pos = base;
            while pos + 2 <= end {
                let matches = discovery.find(
                    input,
                    pos,
                    end - pos,
                    pos.min(window),
                    config.max_distance(),
                );
                rows.push((pos, matches.to_vec()));
                let longest = matches.last().map_or(0, |m| m.length);
                pos += discovery.advance(input, pos, longest, window);
            }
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
    fn replay_preserves_extended_matches_across_horizons() {
        let config = EncoderConfig::new(22, 11, crate::EncoderMode::Generic).unwrap();
        let mut input = vec![b'x'; MAX_INPUT - HORIZON - 7];
        // A period within the narrow scan keeps both passes' skip points identical.
        input.extend_from_slice(&b"compression".repeat(300));
        let mut cache = None;
        walk(&input, 0, config, Pass::Initial, &mut cache);
        assert!(cache.is_some());
        let fresh = walk(&input, 0, config, Pass::Refine, &mut None);
        assert!(fresh.iter().any(|(pos, _)| *pos == MAX_INPUT - HORIZON));
        assert!(
            fresh
                .iter()
                .any(|(_, row)| row.iter().any(|m| m.length >= 64))
        );
        assert_eq!(walk(&input, 0, config, Pass::Refine, &mut cache), fresh);
    }

    #[test]
    fn keeps_large_inputs_and_over_budget_searches_uncached() {
        let config = EncoderConfig::new(10, 11, crate::EncoderMode::Generic).unwrap();
        let input = vec![b'a'; MAX_INPUT + 1];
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
