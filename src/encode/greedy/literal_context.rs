use super::{EncodingBundle, LiteralContextPlan, SplitResult, estimate_entropy, utf8_context_id};

// Approximate the price of opening another tree during clustering only.
// The final decision includes the serialized trees and context map.
const NEW_TREE_BITS: f64 = 128.0;

impl EncodingBundle {
    pub(super) fn adaptive_literals(
        &self,
        input: &[u8],
    ) -> Option<(LiteralContextPlan, SplitResult)> {
        let length = self.literal_frequencies.iter().sum::<usize>();
        if length < 512 {
            return None;
        }
        let mut histograms = vec![vec![0usize; 256]; 64];
        for range in self
            .commands
            .iter()
            .map(|cmd| {
                let start = cmd.parsed.insert_start;
                start..start + cmd.parsed.insert_length
            })
            .chain(std::iter::once(self.tail_start..input.len()))
        {
            for pos in range {
                histograms[utf8_context_id(input, pos)][usize::from(input[pos])] += 1;
            }
        }
        cluster(histograms, length)
    }
}

// Start with the most frequent contexts so sparse rows can join an established
// distribution. Unseen contexts default to the most frequent context's tree.
fn cluster(
    histograms: Vec<Vec<usize>>,
    length: usize,
) -> Option<(LiteralContextPlan, SplitResult)> {
    let mut order: Vec<_> = histograms.into_iter().enumerate().collect();
    order.sort_by_cached_key(|(_, h)| std::cmp::Reverse(h.iter().sum::<usize>()));
    let mut map = [0; 64];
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
        map[id] = index as u8;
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
    let count = groups.len();
    (count > 1).then(|| {
        (
            LiteralContextPlan { count, map },
            SplitResult::single_block(length, groups),
        )
    })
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
        let (plan, split) = cluster(rows, 2351).unwrap();
        assert_eq!(plan.count, 2);
        assert_eq!(plan.map[3], plan.map[17]);
        assert_ne!(plan.map[3], plan.map[60]);
        assert_eq!(plan.map[0], plan.map[3]);
        let shared = &split.histograms[usize::from(plan.map[3])];
        assert_eq!(&shared[..2], &[1450, 1]);
        assert_eq!(split.histograms[usize::from(plan.map[60])][255], 900);
    }

    #[test]
    fn sparse_contexts_do_not_pay_for_a_second_tree() {
        let mut rows = vec![vec![0; 256]; 64];
        rows[0][0] = 1024;
        rows[1][255] = 2;
        assert!(cluster(rows, 1026).is_none());
    }
}
