use super::block_split::BlockSplit;
use super::{EncodingBundle, SplitResult, estimate_entropy, literal_context_id};

const CODE_LENGTH_CODES: usize = 18;
// Bound traceback storage. Larger metablocks can still reuse the greedy split.
const MAX_SEGMENT_LITERALS: usize = 1 << 18;

impl EncodingBundle {
    fn literal_positions(&self, end: usize) -> impl Iterator<Item = usize> + '_ {
        self.commands
            .iter()
            .flat_map(|cmd| {
                let start = cmd.insert_start as usize;
                start..start + cmd.insert_length as usize
            })
            .chain(self.tail_start..end)
    }

    pub(super) fn global_literals(&self, input: &[u8]) -> Option<(Vec<u8>, SplitResult)> {
        let length = self.literal_frequencies.iter().sum::<usize>();
        if length < 512 {
            return None;
        }
        let mut histograms = vec![vec![0; 256]; 64];
        for pos in self.literal_positions(input.len()) {
            histograms[literal_context_id(input, pos, self.literal_mode)]
                [usize::from(input[pos])] += 1;
        }
        let (map, groups) = cluster(histograms)?;
        Some((map, SplitResult::single_block(length, groups)))
    }

    pub(super) fn regional_literals(&self, input: &[u8]) -> Option<(Vec<u8>, SplitResult)> {
        // Only pay for regional models when the initial splitter detected
        // a distribution change. Cluster across types so they can share trees.
        let initial = &self.splits.literal.split;
        if initial.num_types() < 2 {
            return None;
        }
        let length = self.literal_frequencies.iter().sum::<usize>();
        let split = if length <= MAX_SEGMENT_LITERALS {
            let data: Vec<_> = self
                .literal_positions(input.len())
                .map(|pos| input[pos])
                .collect();
            BlockSplit::segment(&data)?
        } else if initial.num_types() <= 16 {
            initial.clone()
        } else {
            return None;
        };
        let mut histograms = vec![vec![0; 256]; 64 * split.num_types()];
        for (pos, block) in self
            .literal_positions(input.len())
            .zip(split.symbol_types())
        {
            histograms[block * 64 + literal_context_id(input, pos, self.literal_mode)]
                [usize::from(input[pos])] += 1;
        }
        let (map, histograms) = cluster(histograms)?;
        Some((map, SplitResult { split, histograms }))
    }
}

// Start with the most frequent contexts so sparse rows can join an established
// distribution. Unseen contexts default to the most frequent context's tree.
fn cluster(histograms: Vec<Vec<usize>>) -> Option<(Vec<u8>, Vec<Vec<usize>>)> {
    let mut order: Vec<_> = histograms.into_iter().enumerate().collect();
    order.sort_by_cached_key(|(_, h)| std::cmp::Reverse(h.iter().sum::<usize>()));
    let mut map = vec![0; order.len()];
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut costs = Vec::new();
    for (id, row) in order {
        if row.iter().all(|&n| n == 0) {
            break;
        }
        let row_cost = population_cost(&row);
        let mut best = row_cost;
        let mut index = groups.len();
        let mut merged = [0; 256];
        for (i, group) in groups.iter().enumerate() {
            for j in 0..256 {
                merged[j] = group[j] + row[j];
            }
            let delta = population_cost(&merged) - costs[i];
            if delta < best {
                best = delta;
                index = i;
            }
        }
        map[id] = u8::try_from(index).ok()?;
        if index == groups.len() {
            costs.push(row_cost);
            groups.push(row);
        } else {
            for (n, add) in groups[index].iter_mut().zip(row) {
                *n += add;
            }
            costs[index] += best;
        }
    }
    (groups.len() > 1).then_some((map, groups))
}

fn population_cost(histogram: &[usize]) -> f64 {
    const ONE: f64 = 12.0;
    const TWO: f64 = 20.0;
    const THREE: f64 = 28.0;
    const FOUR: f64 = 37.0;
    let mut nonzero = [0_usize; 5];
    let mut count = 0_usize;
    let mut total = 0_usize;
    for (symbol, &n) in histogram.iter().enumerate() {
        total += n;
        if n > 0 {
            if count < 4 {
                nonzero[count] = symbol;
            }
            count += 1;
        }
    }
    if total == 0 {
        return ONE;
    }
    if count == 1 {
        return ONE;
    }
    if count == 2 {
        return TWO + total as f64;
    }
    if count == 3 {
        let a = histogram[nonzero[0]];
        let b = histogram[nonzero[1]];
        let c = histogram[nonzero[2]];
        return THREE + (2 * (a + b + c) - a.max(b).max(c)) as f64;
    }
    if count == 4 {
        let mut h = [
            histogram[nonzero[0]],
            histogram[nonzero[1]],
            histogram[nonzero[2]],
            histogram[nonzero[3]],
        ];
        h.sort_unstable_by(|a, b| b.cmp(a));
        let h23 = h[2] + h[3];
        let hmax = h23.max(h[0]);
        return FOUR + (3 * h23 + 2 * (h[0] + h[1]) - hmax) as f64;
    }
    let log2total = (total as f64).log2();
    let mut bits = 0.0_f64;
    let mut max_depth = 1_usize;
    let mut depth_histo = [0_usize; CODE_LENGTH_CODES];
    let mut index = 0_usize;
    while index < histogram.len() {
        if histogram[index] > 0 {
            let log2p = log2total - (histogram[index] as f64).log2();
            bits += histogram[index] as f64 * log2p;
            let depth = (log2p + 0.5) as usize;
            let depth = depth.min(15);
            max_depth = max_depth.max(depth);
            depth_histo[depth] += 1;
            index += 1;
        } else {
            let mut reps = 1_usize;
            index += 1;
            while index < histogram.len() && histogram[index] == 0 {
                reps += 1;
                index += 1;
            }
            if index == histogram.len() {
                break;
            }
            if reps < 3 {
                depth_histo[0] += reps;
            } else {
                let mut reps = reps - 2;
                while reps > 0 {
                    depth_histo[17] += 1;
                    bits += 3.0;
                    reps >>= 3;
                }
            }
        }
    }
    bits + (18 + 2 * max_depth) as f64 + estimate_entropy(&depth_histo)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_shares_similar_rows_and_preserves_symbol_counts() {
        let mut rows = vec![vec![0; 256]; 64];
        rows[3][0] = 1000;
        rows[3][1] = 500;
        rows[17][0] = 450;
        rows[17][1] = 20;
        rows[60][254] = 600;
        rows[60][255] = 600;
        let (map, groups) = cluster(rows).unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(map[3], map[17]);
        assert_ne!(map[3], map[60]);
        assert_eq!(map[0], map[3]);
        let shared = &groups[usize::from(map[3])];
        assert_eq!(&shared[..2], &[1450, 520]);
        let separate = &groups[usize::from(map[60])];
        assert_eq!(&separate[254..256], &[600, 600]);
    }

    #[test]
    fn sparse_contexts_do_not_pay_for_a_second_tree() {
        let mut rows = vec![vec![0; 256]; 64];
        rows[0][0] = 1024;
        rows[1][0] = 2;
        assert!(cluster(rows).is_none());
    }

    #[test]
    fn single_symbol_contexts_keep_their_own_zero_bit_tree() {
        let mut rows = vec![vec![0; 256]; 64];
        rows[0][0] = 1024;
        rows[1][255] = 2;
        let (map, groups) = cluster(rows).unwrap();
        assert_eq!(groups.len(), 2);
        assert_ne!(map[0], map[1]);
    }
}
