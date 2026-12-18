//! Refine literal block boundaries with a fixed penalty for switching trees.
use super::BlockSplit;

const TYPES: usize = 16;
const SWITCH_BITS: i32 = 18;
const SCALE: i32 = 256;

impl BlockSplit {
    pub(in crate::encode::greedy) fn segment(data: &[u8]) -> Option<Self> {
        let k = (data.len() / 1024).min(TYPES);
        if k < 2 {
            return None;
        }
        // Seed from contiguous regions, then fit the symbol prices to the
        // assignments from each pass. A type can recur in disjoint regions.
        let mut counts = vec![[0usize; 256]; k];
        for (i, &symbol) in data.iter().enumerate() {
            counts[i * k / data.len()][usize::from(symbol)] += 1;
        }
        let mut trace = vec![(0u16, 0u8); data.len()];
        let mut prices = vec![[0i32; TYPES]; 256];
        for _ in 0..3 {
            for (i, h) in counts.iter().enumerate() {
                let n = h.iter().sum::<usize>() as f64;
                for (p, &c) in prices.iter_mut().zip(h) {
                    p[i] = (((n + 128.0) / (c as f64 + 0.5)).log2() * f64::from(SCALE)) as i32;
                }
            }
            let mut costs = [0i32; TYPES];
            let switch_limit = SWITCH_BITS * SCALE;
            let cost_slice = &mut costs[..k];
            for (&symbol, step) in data.iter().zip(&mut trace) {
                let row = &prices[usize::from(symbol)];
                let mut best = i32::MAX;
                let mut id = 0_usize;
                for (i, (cost, &price)) in cost_slice.iter_mut().zip(&row[..k]).enumerate() {
                    let value = *cost + price;
                    *cost = value;
                    if value < best {
                        best = value;
                        id = i;
                    }
                }
                // Switching from the cheapest path dominates every path
                // more than SWITCH_BITS behind. Only those paths need a
                // predecessor other than themselves during traceback.
                let mut mask = 0_u16;
                for (i, cost) in cost_slice.iter_mut().enumerate() {
                    let value = *cost - best;
                    if value > switch_limit {
                        *cost = switch_limit;
                        mask |= 1 << i;
                    } else {
                        *cost = value;
                    }
                }
                *step = (mask, id as u8);
            }
            counts.fill([0; 256]);
            let mut id = trace.last()?.1;
            for (&symbol, (mask, best)) in data.iter().zip(&mut trace).rev() {
                if *mask & (1 << id) != 0 {
                    id = *best;
                }
                *best = id;
                counts[usize::from(id)][usize::from(symbol)] += 1;
            }
        }
        // RFC 7932 starts with type zero. Number used types in first-use order.
        let mut map = [None; TYPES];
        let mut split = BlockSplit {
            types: Vec::new(),
            lengths: Vec::new(),
            num_types: 0,
        };
        for (_, id) in trace {
            let kind = *map[usize::from(id)].get_or_insert_with(|| {
                split.num_types += 1;
                (split.num_types - 1) as u8
            });
            if split.types.last() != Some(&kind) {
                split.types.push(kind);
                split.lengths.push(0);
            }
            *split.lengths.last_mut().unwrap() += 1;
        }
        (split.num_types > 1).then_some(split)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recurring_distributions_reuse_types_at_unaligned_boundaries() {
        let mut data = vec![b'a'; 1333];
        data.resize(3820, b'b');
        data.resize(5500, b'a');
        let split = BlockSplit::segment(&data).unwrap();
        assert_eq!(split.types, [0, 1, 0]);
        assert_eq!(split.lengths, [1333, 2487, 1680]);
        assert_eq!(split.num_types(), 2);
        assert!(
            split
                .symbol_types()
                .eq(data.iter().map(|&s| usize::from(s == b'b')))
        );
    }

    #[test]
    fn uniform_data_does_not_need_switches() {
        assert!(BlockSplit::segment(&[42; 8192]).is_none());
    }
}
