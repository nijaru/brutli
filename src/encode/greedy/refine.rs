//! High-quality parse selection. Prices guide the search; only exact wire
//! costs decide between parses, and ties preserve the earlier candidate.

use super::optimal::{self, Costs, Pass};
use super::{
    DUAL_PARSE_LIMIT, EncodingBundle, LITERAL_ONLY_MAX_SIZE, LITERAL_ONLY_MIN_SIZE, SplitResult,
    build_bundle, is_mostly_utf8, uses_wide_q11_passes,
};

struct Candidate {
    bundle: EncodingBundle,
    bits: usize,
    // None keeps the greedy finder's current cache. A literal-only parse
    // restores the incoming cache, not the one left by the greedy parse.
    distances: Option<[usize; 4]>,
}

impl Candidate {
    fn consider(&mut self, other: Self) {
        if other.bits < self.bits {
            *self = other;
        }
    }
}

struct Refinement<'a> {
    input: &'a [u8],
    start: usize,
    is_last: bool,
    prefix_bits: usize,
}

impl Refinement<'_> {
    fn size(&self, bundle: &EncodingBundle) -> usize {
        bundle.best_body_bits(
            self.is_last,
            self.input.len() - self.start,
            self.prefix_bits,
        )
    }

    fn score(&self, bundle: EncodingBundle, distances: Option<[usize; 4]>) -> Candidate {
        Candidate {
            bits: self.size(&bundle),
            bundle,
            distances,
        }
    }

    fn try_literals(&self, candidate: &mut Candidate, (map, split): (Vec<u8>, SplitResult)) {
        let bundle = &mut candidate.bundle;
        let old_map = std::mem::replace(&mut bundle.literal_map, map);
        let old_split = std::mem::replace(&mut bundle.splits.literal, split);
        let trial = self.size(bundle);
        if trial < candidate.bits {
            candidate.bits = trial;
        } else {
            bundle.literal_map = old_map;
            bundle.splits.literal = old_split;
        }
    }

    fn try_split(&self, candidate: &mut Candidate) {
        let bundle = &mut candidate.bundle;
        let (map, distance_map, splits) = bundle.high_quality_split(self.input);
        let old_map = std::mem::replace(&mut bundle.literal_map, map);
        let old_distance_map = std::mem::replace(&mut bundle.distance_map, distance_map);
        let old_splits = std::mem::replace(&mut bundle.splits, splits);
        let trial = self.size(bundle);
        if trial < candidate.bits {
            candidate.bits = trial;
        } else {
            bundle.literal_map = old_map;
            bundle.distance_map = old_distance_map;
            bundle.splits = old_splits;
        }
    }

    fn literal_only(&self, greedy: &EncodingBundle, initial: [usize; 4]) -> Option<Candidate> {
        let length = self.input.len() - self.start;
        if !(LITERAL_ONLY_MIN_SIZE..=LITERAL_ONLY_MAX_SIZE).contains(&length)
            || greedy.literal_frequencies.iter().sum::<usize>() * 2 < length
        {
            return None;
        }
        let bundle = build_bundle(
            self.input,
            self.start,
            greedy.config,
            Vec::new(),
            self.start,
        )?;
        let mut candidate = self.score(bundle, Some(initial));
        if let Some(global) = candidate.bundle.global_literals(self.input) {
            self.try_literals(&mut candidate, global);
        }
        // A winning global model already has a single literal block.
        if let Some(regional) = candidate.bundle.regional_literals(self.input) {
            self.try_literals(&mut candidate, regional);
        }
        self.try_split(&mut candidate);
        Some(candidate)
    }
}

impl EncodingBundle {
    fn prices(&self, contextual: bool) -> Costs {
        let mut costs = Costs::new(
            &self.literal_frequencies,
            &self.command_frequencies,
            &self.distance_frequencies,
        );
        if contextual && let Ok(map) = self.literal_map.as_slice().try_into() {
            costs.set_contexts(map, &self.splits.literal.histograms, self.literal_mode);
        }
        costs
    }

    pub(super) fn refine(
        self,
        input: &[u8],
        start: usize,
        initial: [usize; 4],
        is_last: bool,
        prefix_bits: usize,
    ) -> (Self, Option<[usize; 4]>) {
        let config = self.config;
        let small = input.len() <= DUAL_PARSE_LIMIT;
        let first = match config.quality() {
            10 if small => Pass::Small,
            10 => Pass::Initial,
            11 if uses_wide_q11_passes(input.len() - start, &input[start..]) => Pass::Refine,
            11 => Pass::Initial,
            _ => return (self, None),
        };
        let scoring = Refinement {
            input,
            start,
            is_last,
            prefix_bits,
        };
        let mut costs = self.prices(true);
        let literals = self.literal_frequencies.iter().sum::<usize>();
        let commands = self.command_frequencies.iter().sum::<usize>();
        // Smooth command prices only for copy-heavy parses.
        let max_literal_ratio = if config.quality() == 10 { 135 } else { 100 };
        if literals * 100 <= commands * max_literal_ratio {
            costs.blend_command_prices();
        }
        let literal_only = scoring.literal_only(&self, initial);
        let mut best = scoring.score(self, None);
        // Only the first pass schedules work: q11 can try both contextual
        // and plain prices, starting from the same incoming distance cache.
        let mut matches = None;
        let mut passes = [Some((first, costs)), None, None];
        for index in 0..passes.len() {
            let Some((pass, prices)) = passes[index].take() else {
                break;
            };
            let (parse, ring) =
                optimal::parse(input, start, config, initial, &prices, pass, &mut matches);
            if parse.commands.is_empty() {
                continue;
            }
            let Some(bundle) = build_bundle(input, start, config, parse.commands, parse.tail_start)
            else {
                continue;
            };
            let mut candidate = scoring.score(bundle, Some(ring));
            // Capture regional boundaries before a global model can replace them.
            let regional = candidate.bundle.regional_literals(input);
            if let Some(global) = candidate.bundle.global_literals(input) {
                scoring.try_literals(&mut candidate, global);
            }
            if index == 0 && config.quality() == 11 {
                // Regional boundaries depend on the parse's literal count and
                // cannot be used to price another parse.
                let bundle = &candidate.bundle;
                let text = small && is_mostly_utf8(input) && candidate.bits * 4 < input.len() * 8;
                let trees = bundle.splits.literal.histograms.len();
                passes[1] = Some((Pass::Refine, bundle.prices(!text || trees > 5)));
                if small && !text && bundle.literal_map.len() == 64 && trees > 1 {
                    passes[2] = Some((Pass::Refine, bundle.prices(false)));
                }
            }
            if let Some(regional) = regional {
                scoring.try_literals(&mut candidate, regional);
            }
            best.consider(candidate);
        }
        drop(matches);
        if let Some(candidate) = literal_only {
            best.consider(candidate);
        }
        scoring.try_split(&mut best);
        (best.bundle, best.distances)
    }
}
