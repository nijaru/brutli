use super::block_split::BlockSplit;
use super::{EncodingBundle, SplitResult, estimate_entropy, utf8_context_id};

const NEW_TREE_BITS: f64 = 128.0;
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
            histograms[utf8_context_id(input, pos)][usize::from(input[pos])] += 1;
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
            histograms[block * 64 + utf8_context_id(input, pos)][usize::from(input[pos])] += 1;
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
        let row_bits = estimate_entropy(&row);
        let mut best = row_bits + NEW_TREE_BITS;
        let mut index = groups.len();
        let mut merged = [0; 256];
        for (i, group) in groups.iter().enumerate() {
            for j in 0..256 {
                merged[j] = group[j] + row[j];
            }
            let delta = estimate_entropy(&merged) - costs[i];
            if delta < best {
                best = delta;
                index = i;
            }
        }
        map[id] = u8::try_from(index).ok()?;
        if index == groups.len() {
            costs.push(row_bits);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_shares_similar_rows_and_preserves_symbol_counts() {
        let mut rows = vec![vec![0; 256]; 64];
        rows[3][0] = 1000;
        rows[17][0] = 450;
        rows[17][1] = 1;
        rows[60][255] = 900;
        let (map, groups) = cluster(rows).unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(map[3], map[17]);
        assert_ne!(map[3], map[60]);
        assert_eq!(map[0], map[3]);
        let shared = &groups[usize::from(map[3])];
        assert_eq!(&shared[..2], &[1450, 1]);
        assert_eq!(groups[usize::from(map[60])][255], 900);
    }

    #[test]
    fn sparse_contexts_do_not_pay_for_a_second_tree() {
        let mut rows = vec![vec![0; 256]; 64];
        rows[0][0] = 1024;
        rows[1][255] = 2;
        assert!(cluster(rows).is_none());
    }
}
