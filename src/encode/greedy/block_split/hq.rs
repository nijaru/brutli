//! High-quality block splitting for qualities 10 and 11, mirroring the
//! upstream `SplitByteVector` iterative entropy-code refinement.

use super::{BlockSplit, SplitResult, cluster_histograms_candidates, fast_log2, log2_table};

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
// Quality 11 uses up to 80 initial entropy codes; quality 10 stays at 32 to
// keep its block search cheap. The old 32-code limit came from the u32
// switch signal; the search now uses a u128 bitset so up to 128 fit.
const HQ11_HISTOGRAM_CAP: usize = 80;
const HQ10_HISTOGRAM_CAP: usize = 32;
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
    switch_signal: &mut [u128],
    block_ids: &mut [u8],
) -> usize {
    let count = histograms.len();
    if count <= 1 {
        block_ids.fill(0);
        return 1;
    }
    debug_assert!(count <= 128);
    let table = log2_table();
    let mut log_totals = [0.0_f64; 128];
    for (index, histogram) in histograms.iter().enumerate() {
        log_totals[index] = fast_log2(histogram.iter().sum::<usize>(), table);
    }
    // Pad to whole switch-mask bytes. Padded lanes cannot win, even
    // when the live histogram count shrinks between refinement passes.
    let stride = count.next_multiple_of(8);
    for (symbol, row) in insert_cost
        .chunks_exact_mut(stride)
        .take(alphabet_size)
        .enumerate()
    {
        row[count..].fill(f64::INFINITY);
        for (index, cost) in row[..count].iter_mut().enumerate() {
            *cost = log_totals[index] - bit_cost(histograms[index][symbol], table);
        }
    }
    let costs = &mut costs[..stride];
    costs.fill(0.0);
    for (byte_index, (&symbol, slot)) in data.iter().zip(switch_signal.iter_mut()).enumerate() {
        let row = &insert_cost[symbol.index() * stride..(symbol.index() + 1) * stride];
        let (minimum, best) = add_costs(costs, row);
        let switch = if byte_index < PROLOGUE_LENGTH {
            switch_cost * (MAX_BLOCK_SWITCH_COST_BIAS + PROLOGUE_SLOPE * byte_index as f64)
        } else {
            switch_cost
        };
        block_ids[byte_index] = best;
        *slot = normalize_costs(costs, minimum, switch);
    }
    let mut block_count = 1_usize;
    let mut byte_index = data.len() - 1;
    let mut current_id = block_ids[byte_index];
    while byte_index > 0 {
        byte_index -= 1;
        if switch_signal[byte_index] & (1_u128 << current_id) != 0
            && current_id != block_ids[byte_index]
        {
            current_id = block_ids[byte_index];
            block_count += 1;
        }
        block_ids[byte_index] = current_id;
    }
    block_count
}

// Four independent minima break the loop-carried dependency. Comparing
// the original indices on ties preserves the scalar scan's first winner.
#[inline(always)]
fn add_costs(costs: &mut [f64], row: &[f64]) -> (f64, u8) {
    let mut minima = [f64::INFINITY; 4];
    let mut indices = [0usize; 4];
    let (chunks, _) = costs.as_chunks_mut::<4>();
    let (adds, _) = row.as_chunks::<4>();
    for (i, (chunk, add)) in chunks.iter_mut().zip(adds).enumerate() {
        for lane in 0..4 {
            let value = chunk[lane] + add[lane];
            chunk[lane] = value;
            if value < minima[lane] {
                minima[lane] = value;
                indices[lane] = 4 * i + lane;
            }
        }
    }
    let mut best = (minima[0], indices[0]);
    for lane in 1..4 {
        let candidate = (minima[lane], indices[lane]);
        if candidate < best {
            best = candidate;
        }
    }
    (best.0, best.1 as u8)
}

#[inline(always)]
fn normalize_costs(costs: &mut [f64], minimum: f64, switch: f64) -> u128 {
    let mut signal = 0;
    let (chunks, _) = costs.as_chunks_mut::<8>();
    for (i, chunk) in chunks.iter_mut().enumerate() {
        let mut mask = 0u8;
        for (lane, cost) in chunk.iter_mut().enumerate() {
            let value = *cost - minimum;
            mask |= u8::from(value >= switch) << lane;
            *cost = if value >= switch { switch } else { value };
        }
        signal |= u128::from(mask) << (i * 8);
    }
    signal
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

fn build_clustered_split(
    block_lengths: &[usize],
    (map, groups): (Vec<u8>, Vec<Vec<usize>>),
) -> SplitResult {
    let mut remap = vec![usize::MAX; groups.len()];
    let mut next_type = 0_usize;
    let mut split = BlockSplit {
        types: Vec::new(),
        lengths: Vec::new(),
        num_types: 0,
    };
    let mut reordered = vec![Vec::new(); groups.len()];
    for (&cluster, &length) in map.iter().zip(block_lengths) {
        let old = usize::from(cluster);
        let mapped = if remap[old] == usize::MAX {
            remap[old] = next_type;
            reordered[next_type] = groups[old].clone();
            next_type += 1;
            remap[old]
        } else {
            remap[old]
        };
        let kind = mapped as u8;
        if split.types.last() == Some(&kind) {
            *split.lengths.last_mut().expect("split has a block") += length;
        } else {
            split.types.push(kind);
            split.lengths.push(length);
        }
    }
    split.num_types = next_type;
    reordered.truncate(next_type);
    SplitResult {
        split,
        histograms: reordered,
    }
}

fn cluster_blocks_variants<T: Symbol>(
    data: &[T],
    block_ids: &[u8],
    alphabet_size: usize,
    num_blocks: usize,
    include_pairwise: bool,
) -> (SplitResult, Vec<SplitResult>) {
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

    let mut candidates =
        cluster_histograms_candidates(block_histograms, include_pairwise).into_iter();
    let primary = build_clustered_split(
        &block_lengths,
        candidates.next().expect("greedy cluster variant"),
    );
    let alternates = candidates
        .map(|clusters| build_clustered_split(&block_lengths, clusters))
        .collect();
    (primary, alternates)
}

fn block_histograms_count<T: Symbol>(data: &[T], alphabet_size: usize) -> Vec<usize> {
    let mut histogram = vec![0; alphabet_size];
    for &symbol in data {
        histogram[symbol.index()] += 1;
    }
    histogram
}

#[cfg(test)]
pub(crate) fn split_symbols<T: Symbol>(
    data: &[T],
    alphabet_size: usize,
    quality: u8,
    kind: Kind,
) -> SplitResult {
    split_symbols_variants(data, alphabet_size, quality, kind).0
}

pub(crate) fn split_symbols_variants<T: Symbol>(
    data: &[T],
    alphabet_size: usize,
    quality: u8,
    kind: Kind,
) -> (SplitResult, Vec<SplitResult>) {
    if data.is_empty() {
        return (
            SplitResult::single_block(0, vec![vec![0; alphabet_size]]),
            Vec::new(),
        );
    }
    let parameters = kind.parameters();
    let cap = if quality >= 11 {
        HQ11_HISTOGRAM_CAP
    } else {
        HQ10_HISTOGRAM_CAP
    };
    let max_histograms = parameters.max_histograms.min(cap);
    let mut count = (data.len() / parameters.symbols_per_histogram + 1).min(max_histograms);
    if data.len() < MIN_LENGTH_FOR_SPLITTING || count <= 1 {
        let mut histogram = vec![0; alphabet_size];
        for &symbol in data {
            histogram[symbol.index()] += 1;
        }
        return (
            SplitResult::single_block(data.len(), vec![histogram]),
            Vec::new(),
        );
    }

    let mut histograms = initial_entropy_codes(data, parameters.stride, alphabet_size, count);
    refine_entropy_codes(data, parameters.stride, &mut histograms);
    let mut block_ids = vec![0_u8; data.len()];
    let stride = count.next_multiple_of(8);
    let mut insert_cost = vec![0.0_f64; alphabet_size * stride];
    let mut costs = vec![0.0_f64; stride];
    let mut switch_signal = vec![0_u128; data.len()];
    let mut num_blocks = 0_usize;
    let iterations = if quality < 11 { 3 } else { 10 };
    let mut next = Vec::new();
    for pass in 0..iterations {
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
        if count == 1 || pass + 1 == iterations {
            break;
        }
        // The next search depends only on these histograms. Once stable,
        // every remaining iteration would choose exactly the same blocks.
        next.resize_with(count, || vec![0; alphabet_size]);
        build_block_histograms(data, &block_ids, &mut next, count);
        if next == histograms {
            break;
        }
        std::mem::swap(&mut histograms, &mut next);
    }
    cluster_blocks_variants(data, &block_ids, alphabet_size, num_blocks, quality >= 11)
}

#[cfg(test)]
mod tests {
    use super::{Kind, split_symbols};

    #[test]
    fn padded_search_matches_scalar_costs_and_ties() {
        for count in 2usize..=128 {
            let width = count.next_multiple_of(8);
            let mut costs = vec![0.0; width];
            let mut reference = costs.clone();
            for step in 0..12 {
                let mut row = vec![f64::INFINITY; width];
                for (i, value) in row[..count].iter_mut().enumerate() {
                    *value = ((i * 5 + step) % 7) as f64;
                }
                let mut best = (f64::INFINITY, 0);
                for (i, cost) in reference.iter_mut().enumerate() {
                    *cost += row[i];
                    if *cost < best.0 {
                        best = (*cost, i as u8);
                    }
                }
                assert_eq!(super::add_costs(&mut costs, &row), best);
                let mut mask = 0u128;
                for (i, cost) in reference.iter_mut().enumerate() {
                    *cost -= best.0;
                    if *cost >= 3.0 {
                        *cost = 3.0;
                        mask |= 1 << i;
                    }
                }
                assert_eq!(super::normalize_costs(&mut costs, best.0, 3.0), mask);
                assert_eq!(costs, reference);
            }
        }
    }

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
    fn clustered_split_handles_256_block_types() {
        let map: Vec<u8> = (0..=255).map(|id| id as u8).collect();
        let lengths = vec![1_usize; 256];
        let groups: Vec<Vec<usize>> = (0..256).map(|id| vec![id + 1]).collect();
        let result = super::build_clustered_split(&lengths, (map, groups));
        assert_eq!(result.split.num_types, 256);
        assert_eq!(result.split.types.len(), 256);
        assert_eq!(result.histograms.len(), 256);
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
