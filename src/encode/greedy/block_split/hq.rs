//! High-quality block splitting for qualities 10 and 11, mirroring the
//! upstream `SplitByteVector` iterative entropy-code refinement.

use super::{BlockSplit, SplitResult, cluster_histograms, fast_log2, log2_table};

pub(crate) trait Symbol: Copy {
    fn index(self) -> usize;
}

impl Symbol for u8 {
    #[inline]
    fn index(self) -> usize {
        usize::from(self)
    }
}

impl Symbol for u16 {
    #[inline]
    fn index(self) -> usize {
        usize::from(self)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Literal,
    Command,
    Distance,
}

#[derive(Clone, Copy)]
struct Parameters {
    symbols_per_histogram: usize,
    max_histograms: usize,
    stride: usize,
    switch_cost: f64,
}

impl Kind {
    fn parameters(self) -> Parameters {
        match self {
            Self::Literal => Parameters {
                symbols_per_histogram: 544,
                max_histograms: 100,
                stride: 70,
                switch_cost: 28.1,
            },
            Self::Command => Parameters {
                symbols_per_histogram: 530,
                max_histograms: 50,
                stride: 40,
                switch_cost: 13.5,
            },
            Self::Distance => Parameters {
                symbols_per_histogram: 544,
                max_histograms: 50,
                stride: 40,
                switch_cost: 14.6,
            },
        }
    }
}

const MIN_LENGTH_FOR_SPLITTING: usize = 128;
// Fewer initial entropy codes keep quality 10/11 block splitting cheap on
// large inputs; upstream starts up to 100 just for clustering to discard most.
const HQ_HISTOGRAM_CAP: usize = 32;
const PROLOGUE_LENGTH: usize = 2000;
const PROLOGUE_SLOPE: f64 = 0.07 / PROLOGUE_LENGTH as f64;
const MAX_BLOCK_SWITCH_COST_BIAS: f64 = 0.77;

fn my_rand(seed: &mut u32) -> u32 {
    *seed = seed.wrapping_mul(16807);
    *seed
}

fn add_vector<T: Symbol>(histogram: &mut [usize], data: &[T], start: usize, length: usize) {
    for &symbol in &data[start..start + length] {
        histogram[symbol.index()] += 1;
    }
}

fn initial_entropy_codes<T: Symbol>(
    data: &[T],
    stride: usize,
    alphabet_size: usize,
    count: usize,
) -> Vec<Vec<usize>> {
    let mut histograms = vec![vec![0; alphabet_size]; count];
    let block_length = data.len() / count;
    let mut seed = 7_u32;
    for (index, histogram) in histograms.iter_mut().enumerate() {
        let mut position = data.len() * index / count;
        if index != 0 {
            position += (my_rand(&mut seed) as usize) % block_length;
        }
        if position + stride >= data.len() {
            position = data.len() - stride - 1;
        }
        add_vector(histogram, data, position, stride);
    }
    histograms
}

fn refine_entropy_codes<T: Symbol>(data: &[T], stride: usize, histograms: &mut [Vec<usize>]) {
    let count = histograms.len();
    let mut iterations = 2 * data.len() / stride + 100;
    iterations = iterations.div_ceil(count) * count;
    let mut seed = 7_u32;
    for iteration in 0..iterations {
        let (position, length) = if stride >= data.len() {
            (0, data.len())
        } else {
            (
                (my_rand(&mut seed) as usize) % (data.len() - stride + 1),
                stride,
            )
        };
        add_vector(&mut histograms[iteration % count], data, position, length);
    }
}

fn bit_cost(count: usize, table: &[f64; super::LOG2_TABLE_SIZE]) -> f64 {
    if count == 0 {
        -2.0
    } else {
        fast_log2(count, table)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors the upstream block-search working-buffer signature"
)]
fn find_blocks<T: Symbol>(
    data: &[T],
    alphabet_size: usize,
    switch_cost: f64,
    histograms: &[Vec<usize>],
    insert_cost: &mut [f64],
    costs: &mut [f64],
    switch_signal: &mut [u8],
    block_ids: &mut [u8],
) -> usize {
    let count = histograms.len();
    if count <= 1 {
        block_ids.fill(0);
        return 1;
    }
    let bitmap_length = count.div_ceil(8);
    let table = log2_table();
    let log_totals: Vec<f64> = histograms
        .iter()
        .map(|histogram| fast_log2(histogram.iter().sum::<usize>(), table))
        .collect();
    for symbol in 0..alphabet_size {
        for index in 0..count {
            insert_cost[symbol * count + index] =
                log_totals[index] - bit_cost(histograms[index][symbol], table);
        }
    }
    let costs = &mut costs[..count];
    costs.fill(0.0);
    let active_signal = &mut switch_signal[..data.len() * bitmap_length];
    active_signal.fill(0);
    for (byte_index, (&symbol, signal)) in data
        .iter()
        .zip(active_signal.chunks_exact_mut(bitmap_length))
        .enumerate()
    {
        let symbol = symbol.index();
        let row = &insert_cost[symbol * count..(symbol + 1) * count];
        let mut minimum = f64::INFINITY;
        for (cost, &add) in costs.iter_mut().zip(row) {
            let value = *cost + add;
            *cost = value;
            if value < minimum {
                minimum = value;
            }
        }
        let mut best = 0_u8;
        let mut found_best = false;
        let mut switch = switch_cost;
        if byte_index < PROLOGUE_LENGTH {
            switch *= MAX_BLOCK_SWITCH_COST_BIAS + PROLOGUE_SLOPE * byte_index as f64;
        }
        for (index, cost) in costs.iter_mut().enumerate() {
            *cost -= minimum;
            if !found_best && *cost <= 0.0 {
                best = index as u8;
                found_best = true;
            }
            if *cost >= switch {
                *cost = switch;
                let byte = index >> 3;
                debug_assert!(byte < bitmap_length);
                // SAFETY: `index < count`, so `byte` is inside this symbol's
                // signal slice.
                unsafe {
                    *signal.get_unchecked_mut(byte) |= 1 << (index & 7);
                }
            }
        }
        block_ids[byte_index] = best;
    }
    let mut block_count = 1_usize;
    let mut byte_index = data.len() - 1;
    let mut current_id = block_ids[byte_index];
    while byte_index > 0 {
        let mask = 1_u8 << (current_id & 7);
        byte_index -= 1;
        let signal = usize::from(current_id >> 3);
        debug_assert!(signal < bitmap_length);
        // SAFETY: `byte_index < data.len()` and `signal < bitmap_length`, so
        // this lies in the initialized active signal region.
        let switched =
            unsafe { *switch_signal.get_unchecked(byte_index * bitmap_length + signal) & mask }
                != 0;
        if switched && current_id != block_ids[byte_index] {
            current_id = block_ids[byte_index];
            block_count += 1;
        }
        block_ids[byte_index] = current_id;
    }
    block_count
}

fn remap_block_ids(block_ids: &mut [u8], count: usize) -> usize {
    let mut mapping = vec![u8::MAX; count];
    let mut next = 0_u8;
    for id in block_ids.iter_mut() {
        let slot = usize::from(*id);
        if mapping[slot] == u8::MAX {
            mapping[slot] = next;
            next += 1;
        }
        *id = mapping[slot];
    }
    usize::from(next)
}

fn build_block_histograms<T: Symbol>(
    data: &[T],
    block_ids: &[u8],
    histograms: &mut [Vec<usize>],
    count: usize,
) {
    for histogram in &mut histograms[..count] {
        histogram.fill(0);
    }
    for (&symbol, &block) in data.iter().zip(block_ids) {
        histograms[usize::from(block)][symbol.index()] += 1;
    }
}

fn cluster_blocks<T: Symbol>(
    data: &[T],
    block_ids: &[u8],
    alphabet_size: usize,
    num_blocks: usize,
) -> SplitResult {
    let mut block_lengths = Vec::with_capacity(num_blocks);
    let mut block_histograms = Vec::with_capacity(num_blocks);
    let mut position = 0_usize;
    let mut current_id = block_ids[0];
    for (index, &id) in block_ids.iter().enumerate() {
        if id != current_id {
            block_histograms.push(block_histograms_count(
                &data[position..index],
                alphabet_size,
            ));
            block_lengths.push(index - position);
            position = index;
            current_id = id;
        }
    }
    block_histograms.push(block_histograms_count(&data[position..], alphabet_size));
    block_lengths.push(data.len() - position);
    debug_assert_eq!(block_lengths.len(), num_blocks);

    let (map, groups) = cluster_histograms(block_histograms);
    let mut remap = vec![u8::MAX; groups.len()];
    let mut next_type = 0_usize;
    let mut split = BlockSplit {
        types: Vec::new(),
        lengths: Vec::new(),
        num_types: 0,
    };
    let mut reordered = vec![Vec::new(); groups.len()];
    for (block, (&cluster, &length)) in map.iter().zip(&block_lengths).enumerate() {
        let old = usize::from(cluster);
        let kind = if remap[old] == u8::MAX {
            remap[old] = next_type as u8;
            reordered[next_type] = groups[old].clone();
            next_type += 1;
            (next_type - 1) as u8
        } else {
            remap[old]
        };
        if split.types.last() == Some(&kind) {
            *split.lengths.last_mut().expect("split has a block") += length;
        } else {
            split.types.push(kind);
            split.lengths.push(length);
        }
        let _ = block;
    }
    split.num_types = next_type;
    reordered.truncate(next_type);
    SplitResult {
        split,
        histograms: reordered,
    }
}

fn block_histograms_count<T: Symbol>(data: &[T], alphabet_size: usize) -> Vec<usize> {
    let mut histogram = vec![0; alphabet_size];
    for &symbol in data {
        histogram[symbol.index()] += 1;
    }
    histogram
}

pub(crate) fn split_symbols<T: Symbol>(
    data: &[T],
    alphabet_size: usize,
    quality: u8,
    kind: Kind,
) -> SplitResult {
    if data.is_empty() {
        return SplitResult::single_block(0, vec![vec![0; alphabet_size]]);
    }
    let parameters = kind.parameters();
    let max_histograms = parameters.max_histograms.min(HQ_HISTOGRAM_CAP);
    let mut count = (data.len() / parameters.symbols_per_histogram + 1).min(max_histograms);
    if data.len() < MIN_LENGTH_FOR_SPLITTING || count <= 1 {
        let mut histogram = vec![0; alphabet_size];
        for &symbol in data {
            histogram[symbol.index()] += 1;
        }
        return SplitResult::single_block(data.len(), vec![histogram]);
    }

    let mut histograms = initial_entropy_codes(data, parameters.stride, alphabet_size, count);
    refine_entropy_codes(data, parameters.stride, &mut histograms);
    let mut block_ids = vec![0_u8; data.len()];
    let mut insert_cost = vec![0.0_f64; alphabet_size * count];
    let mut costs = vec![0.0_f64; count];
    let bitmap_length = count.div_ceil(8);
    let mut switch_signal = vec![0_u8; data.len() * bitmap_length];
    let mut num_blocks = 0_usize;
    let iterations = if quality < 11 { 3 } else { 5 };
    for _ in 0..iterations {
        num_blocks = find_blocks(
            data,
            alphabet_size,
            parameters.switch_cost,
            &histograms,
            &mut insert_cost,
            &mut costs,
            &mut switch_signal,
            &mut block_ids,
        );
        count = remap_block_ids(&mut block_ids, count);
        build_block_histograms(data, &block_ids, &mut histograms, count);
        histograms.truncate(count);
    }
    cluster_blocks(data, &block_ids, alphabet_size, num_blocks)
}

#[cfg(test)]
mod tests {
    use super::{Kind, split_symbols};

    fn symbol_types_lengths(split: &super::BlockSplit) -> Vec<(usize, usize)> {
        split
            .types
            .iter()
            .zip(&split.lengths)
            .map(|(&kind, &length)| (usize::from(kind), length))
            .collect()
    }

    #[test]
    fn splits_distinct_regions_into_reusable_block_types() {
        let mut data = vec![0_u8; 8192];
        data[4096..].fill(1);
        let result = split_symbols(&data, 256, 11, Kind::Literal);
        assert!(result.split.num_types() > 1);
        assert_eq!(result.split.lengths.iter().sum::<usize>(), data.len());
        assert_eq!(
            result
                .split
                .symbol_types()
                .zip(&data)
                .filter(|&(block, &symbol)| block == usize::from(symbol))
                .count(),
            data.len()
        );
        assert_eq!(
            result
                .histograms
                .iter()
                .map(|h| h.iter().sum::<usize>())
                .sum::<usize>(),
            data.len()
        );
        assert!(symbol_types_lengths(&result.split).len() >= 2);
        // Deterministic for the same input.
        let again = split_symbols(&data, 256, 11, Kind::Literal);
        assert_eq!(
            symbol_types_lengths(&again.split),
            symbol_types_lengths(&result.split)
        );
    }

    #[test]
    fn short_inputs_use_a_single_block() {
        let data = vec![7_u8; 40];
        let result = split_symbols(&data, 256, 11, Kind::Literal);
        assert_eq!(result.split.num_types(), 1);
        assert_eq!(result.split.lengths, [40]);
        assert_eq!(result.histograms[0][7], 40);
    }

    #[test]
    fn splits_wide_alphabets_without_losing_symbols() {
        let data: Vec<u16> = (0..4096).map(|index| ((index * 73) % 704) as u16).collect();
        let result = split_symbols(&data, 704, 10, Kind::Command);
        let count: usize = result
            .histograms
            .iter()
            .map(|h| h.iter().sum::<usize>())
            .sum();
        assert_eq!(count, data.len());
        assert_eq!(result.split.lengths.iter().sum::<usize>(), data.len());
        for block in &result.histograms {
            assert_eq!(block.len(), 704);
        }
    }
}
