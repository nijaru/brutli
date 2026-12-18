use super::block_split::{BlockSplit, cluster};
use super::{EncodingBundle, SplitResult, literal_context_id};

// Bound traceback storage. Larger metablocks can still reuse the greedy split.
const MAX_SEGMENT_LITERALS: usize = 1 << 18;

impl EncodingBundle {
    pub(super) fn literal_positions(&self, end: usize) -> impl Iterator<Item = usize> + '_ {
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
