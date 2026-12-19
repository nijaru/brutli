use std::sync::OnceLock;

use super::super::bit_writer::BitWriter;
use super::super::prefix_code::{PrefixEncoding, write_var_len_u8};

const MAX_BLOCK_TYPES: usize = 256;
const CODE_LENGTH_CODES: usize = 18;
const BLOCK_LENGTH_ALPHABET_SIZE: usize = 26;
const MAX_CONTEXT_MAP_RUN_LENGTH_PREFIX: u32 = 6;
const CONTEXT_MAP_SYMBOL_BITS: u32 = 9;
const LOG2_TABLE_SIZE: usize = 256;

static LOG2_TABLE: OnceLock<[f64; LOG2_TABLE_SIZE]> = OnceLock::new();

const BLOCK_LENGTH_OFFSETS: [usize; BLOCK_LENGTH_ALPHABET_SIZE] = [
    1, 5, 9, 13, 17, 25, 33, 41, 49, 65, 81, 97, 113, 145, 177, 209, 241, 305, 369, 497, 753, 1265,
    2289, 4337, 8433, 16625,
];
const BLOCK_LENGTH_EXTRA_BITS: [u8; BLOCK_LENGTH_ALPHABET_SIZE] = [
    2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 6, 6, 7, 8, 9, 10, 11, 12, 13, 24,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BlockSplit {
    types: Vec<u8>,
    lengths: Vec<usize>,
    num_types: usize,
}

#[derive(Debug, Clone)]
pub(super) struct SplitResult {
    pub(super) split: BlockSplit,
    pub(super) histograms: Vec<Vec<usize>>,
}

#[derive(Debug, Clone)]
pub(super) struct BlockSplitEncoding {
    split: BlockSplit,
    codes: Option<SwitchCodes>,
}

#[derive(Debug, Clone)]
struct SwitchCodes {
    block_type: PrefixEncoding,
    length: PrefixEncoding,
}

#[derive(Debug)]
pub(super) struct BlockCursor<'a> {
    encoding: &'a BlockSplitEncoding,
    block_index: usize,
    remaining: usize,
    type_calculator: BlockTypeCodeCalculator,
}

#[derive(Debug, Clone, Copy)]
struct BlockLengthCode {
    symbol: u16,
    extra: usize,
    extra_bits: u8,
}

#[derive(Debug, Clone, Copy)]
struct BlockTypeCodeCalculator {
    last_type: usize,
    second_last_type: usize,
}

#[derive(Debug)]
pub(super) struct GreedyBlockSplitter {
    symbol_alphabet_size: usize,
    context_count: usize,
    min_block_size: usize,
    split_threshold: f64,
    max_block_types: usize,
    split: BlockSplit,
    histograms: Vec<Vec<usize>>,
    target_block_size: usize,
    block_size: usize,
    current_histogram: usize,
    last_histograms: [usize; 2],
    last_histogram_totals: [usize; 2],
    last_entropy: [f64; 2],
    merge_last_count: usize,
}

mod hq;
mod segment;
pub(super) use hq::{Kind as HqKind, split_symbols_variants as hq_split_symbols_variants};

impl BlockSplit {
    pub(super) fn num_types(&self) -> usize {
        self.num_types
    }

    pub(super) fn symbol_types(&self) -> impl Iterator<Item = usize> + '_ {
        self.types
            .iter()
            .zip(&self.lengths)
            .flat_map(|(&t, &n)| std::iter::repeat_n(usize::from(t), n))
    }
}

impl SplitResult {
    pub(super) fn single_block(length: usize, histograms: Vec<Vec<usize>>) -> Self {
        Self {
            split: BlockSplit {
                types: vec![0],
                lengths: vec![length],
                num_types: 1,
            },
            histograms,
        }
    }
}

impl BlockSplitEncoding {
    pub(super) fn new(split: BlockSplit) -> Option<Self> {
        if split.num_types == 1 {
            return Some(Self { split, codes: None });
        }

        let mut type_frequencies = vec![0_usize; split.num_types + 2];
        let mut length_frequencies = vec![0_usize; BLOCK_LENGTH_ALPHABET_SIZE];
        let mut calculator = BlockTypeCodeCalculator::new();
        for (index, (&block_type, &length)) in split.types.iter().zip(&split.lengths).enumerate() {
            let type_symbol = calculator.next(block_type);
            if index != 0 {
                type_frequencies[usize::from(type_symbol)] += 1;
            }
            length_frequencies[usize::from(block_length_code(length).symbol)] += 1;
        }

        Some(Self {
            split,
            codes: Some(SwitchCodes {
                block_type: PrefixEncoding::from_frequencies(&type_frequencies)?,
                length: PrefixEncoding::from_frequencies(&length_frequencies)?,
            }),
        })
    }

    pub(super) const fn num_types(&self) -> usize {
        self.split.num_types
    }

    pub(super) fn write_header(&self, writer: &mut BitWriter) {
        write_var_len_u8(
            writer,
            u8::try_from(self.split.num_types - 1).expect("block type count fits in u8"),
        );
        let Some(codes) = &self.codes else {
            return;
        };
        codes.block_type.write_tree(
            writer,
            u16::try_from(self.split.num_types + 2).expect("block-type alphabet fits in u16"),
        );
        codes
            .length
            .write_tree(writer, BLOCK_LENGTH_ALPHABET_SIZE as u16);
        write_block_length(
            writer,
            &codes.length,
            block_length_code(self.split.lengths[0]),
        );
    }

    /// Exact bits written by block switches when consuming `symbols` symbols.
    pub(super) fn switch_bits(&self, symbols: usize) -> usize {
        let Some(codes) = &self.codes else {
            return 0;
        };
        let mut cursor = self.cursor();
        let mut left = symbols;
        let mut bits = 0;
        while left > cursor.remaining {
            left -= cursor.remaining;
            let (block_type, length) = cursor.advance_block();
            bits += usize::from(codes.block_type.symbol_bit_len(block_type))
                + usize::from(codes.length.symbol_bit_len(length.symbol))
                + usize::from(length.extra_bits);
        }
        bits
    }

    pub(super) fn cursor(&self) -> BlockCursor<'_> {
        let mut type_calculator = BlockTypeCodeCalculator::new();
        type_calculator.next(self.split.types[0]);
        BlockCursor {
            encoding: self,
            block_index: 0,
            remaining: self.split.lengths[0],
            type_calculator,
        }
    }
}

impl BlockCursor<'_> {
    fn advance_block(&mut self) -> (u16, BlockLengthCode) {
        self.block_index += 1;
        let split = &self.encoding.split;
        self.remaining = split.lengths[self.block_index];
        let symbol = self.type_calculator.next(split.types[self.block_index]);
        (symbol, block_length_code(self.remaining))
    }

    fn switch_block(&mut self, writer: &mut BitWriter) {
        let (block_type, length) = self.advance_block();
        let codes = self
            .encoding
            .codes
            .as_ref()
            .expect("only multi-type splits switch blocks");
        codes.block_type.write_symbol(writer, block_type);
        write_block_length(writer, &codes.length, length);
    }

    #[inline(always)]
    pub(super) fn before_symbol(&mut self, writer: &mut BitWriter) -> usize {
        if self.encoding.split.num_types == 1 {
            return 0;
        }
        if self.remaining == 0 {
            self.switch_block(writer);
        }
        self.remaining -= 1;
        usize::from(self.encoding.split.types[self.block_index])
    }

    /// Writes a literal run without per-symbol block-cursor checks. A single
    /// block type never switches, so its cursor state can be left untouched.
    #[inline]
    pub(super) fn write_plain_literals(
        &mut self,
        writer: &mut BitWriter,
        codes: &[PrefixEncoding],
        literals: &[u8],
    ) {
        if self.encoding.split.num_types == 1 {
            codes[0].write_literals(writer, literals);
            return;
        }
        let mut offset = 0_usize;
        while offset < literals.len() {
            if self.remaining == 0 {
                self.switch_block(writer);
            }
            let block_type = usize::from(self.encoding.split.types[self.block_index]);
            let count = self.remaining.min(literals.len() - offset);
            codes[block_type].write_literals(writer, &literals[offset..offset + count]);
            self.remaining -= count;
            offset += count;
        }
    }
}

impl BlockTypeCodeCalculator {
    const fn new() -> Self {
        Self {
            last_type: 1,
            second_last_type: 0,
        }
    }

    fn next(&mut self, block_type: u8) -> u16 {
        let block_type = usize::from(block_type);
        let symbol = if block_type == self.last_type + 1 {
            1
        } else if block_type == self.second_last_type {
            0
        } else {
            block_type + 2
        };
        self.second_last_type = self.last_type;
        self.last_type = block_type;
        u16::try_from(symbol).expect("block type symbol fits in u16")
    }
}

impl GreedyBlockSplitter {
    pub(super) fn literals(num_symbols: usize) -> Self {
        Self::new(256, 512, 400.0, num_symbols)
    }

    pub(super) fn contextual_literals(context_count: usize, num_symbols: usize) -> Self {
        Self::with_contexts(256, context_count, 512, 400.0, num_symbols)
    }

    pub(super) fn commands(num_symbols: usize) -> Self {
        Self::new(704, 1024, 500.0, num_symbols)
    }

    pub(super) fn distances(alphabet_size: usize, num_symbols: usize) -> Self {
        Self::new(alphabet_size, 512, 100.0, num_symbols)
    }

    fn new(
        symbol_alphabet_size: usize,
        min_block_size: usize,
        split_threshold: f64,
        num_symbols: usize,
    ) -> Self {
        Self::with_contexts(
            symbol_alphabet_size,
            1,
            min_block_size,
            split_threshold,
            num_symbols,
        )
    }

    fn with_contexts(
        symbol_alphabet_size: usize,
        context_count: usize,
        min_block_size: usize,
        split_threshold: f64,
        num_symbols: usize,
    ) -> Self {
        debug_assert!(context_count > 0 && context_count <= MAX_BLOCK_TYPES);
        let max_block_types = MAX_BLOCK_TYPES / context_count;
        let max_num_blocks = num_symbols / min_block_size + 1;
        let max_num_types = max_num_blocks.min(max_block_types + 1);
        let histogram_size = symbol_alphabet_size * context_count;
        Self {
            symbol_alphabet_size,
            context_count,
            min_block_size,
            split_threshold,
            max_block_types,
            split: BlockSplit {
                types: Vec::with_capacity(max_num_blocks),
                lengths: Vec::with_capacity(max_num_blocks),
                num_types: 0,
            },
            histograms: vec![vec![0_usize; histogram_size]; max_num_types],
            target_block_size: min_block_size,
            block_size: 0,
            current_histogram: 0,
            last_histograms: [0, 0],
            last_histogram_totals: [0, 0],
            last_entropy: [0.0, 0.0],
            merge_last_count: 0,
        }
    }

    /// Fold a plain literal run into frequencies and the single-context
    /// block splitter without per-symbol generic context overhead.
    #[inline(always)]
    pub(super) fn add_literal_run(&mut self, mut literals: &[u8], frequencies: &mut [usize]) {
        debug_assert_eq!(self.context_count, 1);
        debug_assert_eq!(self.symbol_alphabet_size, 256);
        while !literals.is_empty() {
            debug_assert!(self.block_size < self.target_block_size);
            let count = literals.len().min(self.target_block_size - self.block_size);
            let histogram = &mut self.histograms[self.current_histogram];
            for &literal in &literals[..count] {
                let symbol = usize::from(literal);
                frequencies[symbol] += 1;
                histogram[symbol] += 1;
            }
            self.block_size += count;
            literals = &literals[count..];
            if self.block_size == self.target_block_size {
                self.finish_block(false);
            }
        }
    }

    #[inline(always)]
    pub(super) fn add_symbol(&mut self, symbol: usize) {
        self.add_context_symbol(symbol, 0);
    }

    #[inline(always)]
    pub(super) fn add_context_symbol(&mut self, symbol: usize, context: usize) {
        debug_assert!(symbol < self.symbol_alphabet_size);
        debug_assert!(context < self.context_count);
        let composite_symbol = context * self.symbol_alphabet_size + symbol;
        self.histograms[self.current_histogram][composite_symbol] += 1;
        self.block_size += 1;
        if self.block_size == self.target_block_size {
            self.finish_block(false);
        }
    }

    pub(super) fn finish(mut self) -> SplitResult {
        self.finish_block(true);
        self.histograms.truncate(self.split.num_types);
        let histograms = if self.context_count == 1 {
            self.histograms
        } else {
            self.histograms
                .into_iter()
                .flat_map(|histogram| {
                    histogram
                        .chunks_exact(self.symbol_alphabet_size)
                        .map(<[usize]>::to_vec)
                        .collect::<Vec<_>>()
                })
                .collect()
        };
        SplitResult {
            split: self.split,
            histograms,
        }
    }

    fn finish_block(&mut self, is_final: bool) {
        let current_total = self.block_size;
        self.block_size = self.block_size.max(self.min_block_size);
        if self.split.types.is_empty() {
            self.split.types.push(0);
            self.split.lengths.push(self.block_size);
            let entropy = self.histogram_entropy(&self.histograms[0], current_total);
            self.last_histogram_totals = [current_total, current_total];
            self.last_entropy = [entropy, entropy];
            self.split.num_types = 1;
            self.current_histogram += 1;
            self.clear_current_histogram();
            self.block_size = 0;
        } else if self.block_size > 0 {
            let current = self.current_histogram;
            let entropy = self.histogram_entropy(&self.histograms[current], current_total);
            let combined_totals = [
                current_total + self.last_histogram_totals[0],
                current_total + self.last_histogram_totals[1],
            ];
            let combined_entropy = [
                self.combined_histogram_entropy(
                    current,
                    self.last_histograms[0],
                    combined_totals[0],
                ),
                self.combined_histogram_entropy(
                    current,
                    self.last_histograms[1],
                    combined_totals[1],
                ),
            ];
            let difference = [
                combined_entropy[0] - entropy - self.last_entropy[0],
                combined_entropy[1] - entropy - self.last_entropy[1],
            ];

            if self.split.num_types < self.max_block_types
                && difference[0] > self.split_threshold
                && difference[1] > self.split_threshold
            {
                self.split.types.push(self.split.num_types as u8);
                self.split.lengths.push(self.block_size);
                self.last_histograms[1] = self.last_histograms[0];
                self.last_histograms[0] = self.split.num_types;
                self.last_histogram_totals[1] = self.last_histogram_totals[0];
                self.last_histogram_totals[0] = current_total;
                self.last_entropy[1] = self.last_entropy[0];
                self.last_entropy[0] = entropy;
                self.split.num_types += 1;
                self.current_histogram += 1;
                self.clear_current_histogram();
                self.reset_after_split();
            } else if difference[1] < difference[0] - 20.0 {
                let second_last_type = self.split.types[self.split.types.len() - 2];
                let target = self.last_histograms[1];
                self.split.types.push(second_last_type);
                self.split.lengths.push(self.block_size);
                merge_histograms(&mut self.histograms, current, target);
                self.last_histograms.swap(0, 1);
                self.last_histogram_totals[1] = self.last_histogram_totals[0];
                self.last_histogram_totals[0] = combined_totals[1];
                self.last_entropy[1] = self.last_entropy[0];
                self.last_entropy[0] = combined_entropy[1];
                self.clear_current_histogram();
                self.reset_after_split();
            } else {
                *self
                    .split
                    .lengths
                    .last_mut()
                    .expect("greedy splitter has a previous block") += self.block_size;
                let target = self.last_histograms[0];
                merge_histograms(&mut self.histograms, current, target);
                self.last_histogram_totals[0] = combined_totals[0];
                self.last_entropy[0] = combined_entropy[0];
                if self.split.num_types == 1 {
                    self.last_histogram_totals[1] = self.last_histogram_totals[0];
                    self.last_entropy[1] = self.last_entropy[0];
                }
                self.block_size = 0;
                self.clear_current_histogram();
                self.merge_last_count += 1;
                if self.merge_last_count > 1 {
                    self.target_block_size += self.min_block_size;
                }
            }
        }

        if is_final {
            debug_assert_eq!(self.split.types.len(), self.split.lengths.len());
        }
    }

    fn histogram_entropy(&self, histogram: &[usize], total: usize) -> f64 {
        if self.context_count == 1 {
            bits_entropy_with_total(histogram, total)
        } else {
            histogram
                .chunks_exact(self.symbol_alphabet_size)
                .map(bits_entropy)
                .sum()
        }
    }

    fn combined_histogram_entropy(&self, left: usize, right: usize, total: usize) -> f64 {
        if self.context_count == 1 {
            combined_bits_entropy_with_total(&self.histograms[left], &self.histograms[right], total)
        } else {
            self.histograms[left]
                .chunks_exact(self.symbol_alphabet_size)
                .zip(self.histograms[right].chunks_exact(self.symbol_alphabet_size))
                .map(|(left, right)| combined_bits_entropy(left, right))
                .sum()
        }
    }

    fn clear_current_histogram(&mut self) {
        if let Some(histogram) = self.histograms.get_mut(self.current_histogram) {
            histogram.fill(0);
        }
    }

    fn reset_after_split(&mut self) {
        self.block_size = 0;
        self.merge_last_count = 0;
        self.target_block_size = self.min_block_size;
    }
}

#[cfg(test)]
pub(super) fn split_literals(data: &[u8]) -> SplitResult {
    let mut splitter = GreedyBlockSplitter::literals(data.len());
    for &symbol in data {
        splitter.add_symbol(usize::from(symbol));
    }
    splitter.finish()
}

#[cfg(test)]
pub(super) fn split_contextual_literals(data: &[(u8, u8)], context_count: usize) -> SplitResult {
    let mut splitter = GreedyBlockSplitter::contextual_literals(context_count, data.len());
    for &(symbol, context) in data {
        splitter.add_context_symbol(usize::from(symbol), usize::from(context));
    }
    splitter.finish()
}

#[cfg(test)]
pub(super) fn split_commands(data: &[u16]) -> SplitResult {
    let mut splitter = GreedyBlockSplitter::commands(data.len());
    for &symbol in data {
        splitter.add_symbol(usize::from(symbol));
    }
    splitter.finish()
}

#[cfg(test)]
pub(super) fn split_distances(data: &[u16], alphabet_size: usize) -> SplitResult {
    let mut splitter = GreedyBlockSplitter::distances(alphabet_size, data.len());
    for &symbol in data {
        splitter.add_symbol(usize::from(symbol));
    }
    splitter.finish()
}

pub(super) fn write_context_map(
    writer: &mut BitWriter,
    context_map: &[u8],
    num_clusters: usize,
) -> Option<()> {
    write_var_len_u8(writer, u8::try_from(num_clusters.checked_sub(1)?).ok()?);
    if num_clusters == 1 {
        return Some(());
    }

    let mut transformed = move_to_front_transform(context_map);
    let max_run_length_prefix = run_length_code_zeros(&mut transformed);
    let symbol_mask = (1_u32 << CONTEXT_MAP_SYMBOL_BITS) - 1;
    let alphabet_size = num_clusters.checked_add(max_run_length_prefix as usize)?;
    let mut frequencies = vec![0_usize; alphabet_size];
    for &value in &transformed {
        frequencies[(value & symbol_mask) as usize] += 1;
    }
    let code = PrefixEncoding::from_frequencies(&frequencies)?;

    let use_rle = max_run_length_prefix > 0;
    writer.write_bits(u64::from(use_rle), 1);
    if use_rle {
        writer.write_bits(u64::from(max_run_length_prefix - 1), 4);
    }
    code.write_tree(writer, u16::try_from(alphabet_size).ok()?);
    for value in transformed {
        let symbol = value & symbol_mask;
        let extra = value >> CONTEXT_MAP_SYMBOL_BITS;
        code.write_symbol(writer, u16::try_from(symbol).ok()?);
        if symbol > 0 && symbol <= max_run_length_prefix {
            writer.write_bits(u64::from(extra), u8::try_from(symbol).ok()?);
        }
    }
    writer.write_bits(1, 1);
    Some(())
}

pub(super) fn write_trivial_context_map(
    writer: &mut BitWriter,
    num_types: usize,
    context_bits: usize,
) -> Option<()> {
    write_var_len_u8(writer, u8::try_from(num_types.checked_sub(1)?).ok()?);
    if num_types == 1 {
        return Some(());
    }

    let repeat_code = context_bits.checked_sub(1)?;
    let repeat_bits = (1_usize << repeat_code) - 1;
    let alphabet_size = num_types.checked_add(repeat_code)?;
    let mut frequencies = vec![0_usize; alphabet_size];
    frequencies[repeat_code] = num_types;
    frequencies[0] = 1;
    for frequency in &mut frequencies[context_bits..] {
        *frequency = 1;
    }
    let code = PrefixEncoding::from_frequencies(&frequencies)?;

    writer.write_bits(1, 1);
    writer.write_bits(u64::try_from(repeat_code - 1).ok()?, 4);
    code.write_tree(writer, u16::try_from(alphabet_size).ok()?);
    for block_type in 0..num_types {
        let symbol = if block_type == 0 {
            0
        } else {
            block_type + context_bits - 1
        };
        code.write_symbol(writer, u16::try_from(symbol).ok()?);
        code.write_symbol(writer, u16::try_from(repeat_code).ok()?);
        writer.write_bits(
            u64::try_from(repeat_bits).ok()?,
            u8::try_from(repeat_code).ok()?,
        );
    }
    writer.write_bits(1, 1);
    Some(())
}

fn move_to_front_transform(context_map: &[u8]) -> Vec<u32> {
    let Some(&max_value) = context_map.iter().max() else {
        return Vec::new();
    };
    let mut move_to_front = (0..=max_value).collect::<Vec<_>>();
    let mut transformed = Vec::with_capacity(context_map.len());
    for &value in context_map {
        let index = move_to_front
            .iter()
            .position(|&candidate| candidate == value)
            .expect("context map value is present in move-to-front alphabet");
        transformed.push(index as u32);
        let value = move_to_front.remove(index);
        move_to_front.insert(0, value);
    }
    transformed
}

fn run_length_code_zeros(values: &mut Vec<u32>) -> u32 {
    let mut max_repetitions = 0_u32;
    let mut index = 0_usize;
    while index < values.len() {
        while index < values.len() && values[index] != 0 {
            index += 1;
        }
        let mut repetitions = 0_u32;
        while index < values.len() && values[index] == 0 {
            repetitions += 1;
            index += 1;
        }
        max_repetitions = max_repetitions.max(repetitions);
    }

    let max_prefix = if max_repetitions == 0 {
        0
    } else {
        max_repetitions
            .ilog2()
            .min(MAX_CONTEXT_MAP_RUN_LENGTH_PREFIX)
    };
    let mut encoded = Vec::with_capacity(values.len());
    let mut index = 0_usize;
    while index < values.len() {
        if values[index] != 0 {
            encoded.push(values[index] + max_prefix);
            index += 1;
            continue;
        }

        let mut repetitions = 1_u32;
        while index + (repetitions as usize) < values.len()
            && values[index + repetitions as usize] == 0
        {
            repetitions += 1;
        }
        index += repetitions as usize;
        while repetitions != 0 {
            if repetitions < (2_u32 << max_prefix) {
                let prefix = repetitions.ilog2();
                let extra = repetitions - (1_u32 << prefix);
                encoded.push(prefix + (extra << CONTEXT_MAP_SYMBOL_BITS));
                break;
            }
            let extra = (1_u32 << max_prefix) - 1;
            encoded.push(max_prefix + (extra << CONTEXT_MAP_SYMBOL_BITS));
            repetitions -= (2_u32 << max_prefix) - 1;
        }
    }
    *values = encoded;
    max_prefix
}

fn bits_entropy(histogram: &[usize]) -> f64 {
    bits_entropy_with_total(histogram, histogram.iter().sum())
}

fn bits_entropy_with_total(histogram: &[usize], total: usize) -> f64 {
    entropy_with_total(histogram, total).max(total as f64)
}

pub(super) fn estimate_entropy(histogram: &[usize]) -> f64 {
    entropy_with_total(histogram, histogram.iter().sum())
}

fn entropy_with_total(histogram: &[usize], total: usize) -> f64 {
    if total == 0 {
        return 0.0;
    }
    let table = log2_table();
    let total_log = fast_log2(total, table);
    let mut entropy = 0.0_f64;
    for &count in histogram {
        if count != 0 {
            entropy += count as f64 * (total_log - fast_log2(count, table));
        }
    }
    entropy
}

fn combined_bits_entropy(left: &[usize], right: &[usize]) -> f64 {
    let total = left
        .iter()
        .zip(right)
        .map(|(&left, &right)| left + right)
        .sum::<usize>();
    combined_bits_entropy_with_total(left, right, total)
}

fn combined_bits_entropy_with_total(left: &[usize], right: &[usize], total: usize) -> f64 {
    debug_assert_eq!(left.len(), right.len());
    if total == 0 {
        return 0.0;
    }
    let table = log2_table();
    let total_log = fast_log2(total, table);
    let mut entropy = 0.0_f64;
    for (&left, &right) in left.iter().zip(right) {
        let count = left + right;
        if count != 0 {
            entropy += count as f64 * (total_log - fast_log2(count, table));
        }
    }
    entropy.max(total as f64)
}

fn merge_histograms(histograms: &mut [Vec<usize>], source: usize, target: usize) {
    debug_assert_ne!(source, target);
    let (source_histogram, target_histogram) = if source < target {
        let (before_target, from_target) = histograms.split_at_mut(target);
        (&before_target[source], &mut from_target[0])
    } else {
        let (before_source, from_source) = histograms.split_at_mut(source);
        (&from_source[0], &mut before_source[target])
    };
    for (target, source) in target_histogram.iter_mut().zip(source_histogram) {
        *target += *source;
    }
}

fn log2_table() -> &'static [f64; LOG2_TABLE_SIZE] {
    LOG2_TABLE.get_or_init(|| {
        std::array::from_fn(|value| {
            if value == 0 {
                0.0
            } else {
                (value as f64).log2()
            }
        })
    })
}

fn fast_log2(value: usize, table: &[f64; LOG2_TABLE_SIZE]) -> f64 {
    if value < LOG2_TABLE_SIZE {
        table[value]
    } else {
        (value as f64).log2()
    }
}

fn block_length_code(length: usize) -> BlockLengthCode {
    let symbol = BLOCK_LENGTH_OFFSETS
        .iter()
        .zip(BLOCK_LENGTH_EXTRA_BITS)
        .position(|(&offset, extra_bits)| {
            length >= offset && length - offset < (1_usize << extra_bits)
        })
        .expect("Brotli block-length prefix covers metablock length");
    BlockLengthCode {
        symbol: symbol as u16,
        extra: length - BLOCK_LENGTH_OFFSETS[symbol],
        extra_bits: BLOCK_LENGTH_EXTRA_BITS[symbol],
    }
}

fn write_block_length(writer: &mut BitWriter, code: &PrefixEncoding, length_code: BlockLengthCode) {
    code.write_symbol(writer, length_code.symbol);
    writer.write_bits(length_code.extra as u64, length_code.extra_bits);
}

// Start with the most frequent contexts so sparse rows can join an established
// distribution. Unseen contexts default to the most frequent context's tree.
fn greedy_cluster_histograms(histograms: &[Vec<usize>]) -> (Vec<u8>, Vec<Vec<usize>>) {
    let totals: Vec<usize> = histograms.iter().map(|row| row.iter().sum()).collect();
    let mut order: Vec<usize> = (0..histograms.len()).collect();
    order.sort_by_cached_key(|&id| std::cmp::Reverse(totals[id]));
    let mut map = vec![0; histograms.len()];
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut costs = Vec::new();
    let mut group_totals = Vec::new();
    for id in order {
        let row = &histograms[id];
        let total = totals[id];
        if total == 0 {
            break;
        }
        let row_cost = population_cost(row);
        let mut best = row_cost;
        let mut index = groups.len();
        let mut best_merge = f64::INFINITY;
        let mut best_merge_index = 0;
        for (i, group) in groups.iter().enumerate() {
            let delta = merged_population_cost(group, row, group_totals[i] + total) - costs[i];
            if delta < best_merge {
                best_merge = delta;
                best_merge_index = i;
            }
            if delta < best {
                best = delta;
                index = i;
            }
        }
        if index == groups.len() && groups.len() == usize::from(u8::MAX) + 1 {
            index = best_merge_index;
            best = best_merge;
        }
        map[id] = index as u8;
        if index == groups.len() {
            costs.push(row_cost);
            group_totals.push(total);
            groups.push(row.clone());
        } else {
            for (n, add) in groups[index].iter_mut().zip(row) {
                *n += add;
            }
            group_totals[index] += total;
            costs[index] += best;
        }
    }
    let mut previous = 0_u8;
    for (id, row) in histograms.iter().enumerate() {
        if row.iter().all(|&count| count == 0) {
            map[id] = previous;
        } else {
            previous = map[id];
        }
    }
    (map, groups)
}

fn remap_cluster_histograms(
    histograms: &[Vec<usize>],
    groups: Vec<Vec<usize>>,
) -> (Vec<u8>, Vec<Vec<usize>>) {
    if groups.len() <= 1 || histograms.is_empty() {
        return (vec![0; histograms.len()], groups);
    }
    let group_totals: Vec<usize> = groups.iter().map(|group| group.iter().sum()).collect();
    let mut group_costs = Vec::with_capacity(groups.len());
    for group in &groups {
        group_costs.push(population_cost(group));
    }
    let mut remapped = vec![0_u8; histograms.len()];
    let mut new_groups = vec![vec![0_usize; histograms[0].len()]; groups.len()];
    let mut previous_group = 0_usize;
    for (id, row) in histograms.iter().enumerate() {
        let row_total = row.iter().sum::<usize>();
        if row_total == 0 {
            remapped[id] = previous_group as u8;
            continue;
        }
        let mut best_group = previous_group;
        let mut best = f64::INFINITY;
        for (g, group) in groups.iter().enumerate() {
            let cost =
                merged_population_cost(group, row, group_totals[g] + row_total) - group_costs[g];
            if cost < best {
                best = cost;
                best_group = g;
            }
        }
        remapped[id] = best_group as u8;
        previous_group = best_group;
        for (dst, &src) in new_groups[best_group].iter_mut().zip(row) {
            *dst += src;
        }
    }
    let mut compact = vec![usize::MAX; groups.len()];
    let mut compact_groups = Vec::new();
    for (g, group) in new_groups.into_iter().enumerate() {
        if group.iter().any(|&count| count != 0) {
            compact[g] = compact_groups.len();
            compact_groups.push(group);
        }
    }
    if compact_groups.is_empty() {
        return (vec![0; histograms.len()], groups);
    }
    for value in &mut remapped {
        *value = compact[usize::from(*value)] as u8;
    }
    (remapped, compact_groups)
}

type Clusters = (Vec<u8>, Vec<Vec<usize>>);

/// Pairwise clustering prices each histogram against many others. Skip
/// absent symbols in both rows without allocating a merged histogram.
struct Occupied(Vec<u64>);

impl Occupied {
    fn new(histogram: &[usize]) -> Self {
        let mut words = vec![0; histogram.len().div_ceil(64)];
        for (i, &count) in histogram.iter().enumerate() {
            words[i / 64] |= u64::from(count != 0) << (i % 64);
        }
        Self(words)
    }

    fn include(&mut self, other: &Self) {
        for (dst, src) in self.0.iter_mut().zip(&other.0) {
            *dst |= src;
        }
    }

    /// First symbol present in either row at or after `index`.
    fn next_in_union(&self, other: &Self, index: usize) -> Option<usize> {
        let mut word = index / 64;
        let mut mask = (self.0.get(word)? | other.0[word]) & (u64::MAX << (index % 64));
        while mask == 0 {
            word += 1;
            mask = self.0.get(word)? | other.0[word];
        }
        Some(word * 64 + mask.trailing_zeros() as usize)
    }
}

/// Agglomerative clustering modelled on upstream `BrotliClusterHistograms`:
/// pre-cluster batches of 64 histograms, combine by population cost plus the
/// context-map entropy reduction, then reassign every input histogram to its
/// cheapest final cluster (zero rows inherit the previous row's cluster).
fn combines_cluster_histograms(histograms: &[Vec<usize>]) -> Option<Clusters> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;
    #[derive(Clone, Copy)]
    struct Pair {
        delta: f64,
        a: usize,
        b: usize,
        va: u32,
        vb: u32,
    }
    impl PartialEq for Pair {
        fn eq(&self, other: &Self) -> bool {
            self.delta.to_bits() == other.delta.to_bits() && self.a == other.a && self.b == other.b
        }
    }
    impl Eq for Pair {}
    impl PartialOrd for Pair {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }
    impl Ord for Pair {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            self.delta
                .total_cmp(&other.delta)
                .then(self.a.cmp(&other.a))
                .then(self.b.cmp(&other.b))
        }
    }
    struct Group {
        hist: Vec<usize>,
        occupied: Occupied,
        total: usize,
        cost: f64,
        size: usize,
        members: Vec<usize>,
    }
    impl Group {
        fn merged_cost(&self, other: &Self) -> f64 {
            // Empty contexts still affect cluster sizes and tie-breaking,
            // but adding them cannot change the symbol distribution.
            if self.total == 0 {
                other.cost
            } else if other.total == 0 {
                self.cost
            } else {
                population_cost_by(
                    self.hist.len(),
                    self.total + other.total,
                    |i| self.hist[i] + other.hist[i],
                    Some((&self.occupied, &other.occupied)),
                )
            }
        }
    }
    fn cluster_cost_diff(size_a: usize, size_b: usize) -> f64 {
        let size_c = size_a + size_b;
        let table = log2_table();
        let a = size_a as f64 * fast_log2(size_a, table);
        let b = size_b as f64 * fast_log2(size_b, table);
        let c = size_c as f64 * fast_log2(size_c, table);
        a + b - c
    }
    fn pair_delta(left: &Group, right: &Group, merged: f64) -> f64 {
        0.5 * cluster_cost_diff(left.size, right.size) + merged - left.cost - right.cost
    }
    fn merge_batch(mut groups: Vec<Group>) -> Vec<Group> {
        let n = groups.len();
        if n <= 1 {
            return groups;
        }
        let mut active = vec![true; n];
        let mut version = vec![0_u32; n];
        let mut heap: BinaryHeap<Reverse<Pair>> = BinaryHeap::new();
        for a in 0..n {
            for b in a + 1..n {
                let merged = groups[a].merged_cost(&groups[b]);
                let delta = pair_delta(&groups[a], &groups[b], merged);
                if delta < 0.0 {
                    heap.push(Reverse(Pair {
                        delta,
                        a,
                        b,
                        va: 0,
                        vb: 0,
                    }));
                }
            }
        }
        let mut remaining = n;
        while let Some(Reverse(pair)) = heap.pop() {
            let (a, b) = (pair.a, pair.b);
            if !active[a] || !active[b] || version[a] != pair.va || version[b] != pair.vb {
                continue;
            }
            let [left, right] = groups
                .get_disjoint_mut([a, b])
                .expect("distinct merge pair");
            left.cost = left.merged_cost(right);
            left.members.append(&mut right.members);
            left.total += right.total;
            left.size += right.size;
            left.occupied.include(&right.occupied);
            for (dst, src) in left.hist.iter_mut().zip(&right.hist) {
                *dst += *src;
            }
            active[b] = false;
            version[a] += 1;
            remaining -= 1;
            // Most queued pairs become stale as the batch shrinks. Rebuild
            // only when stale entries outnumber all possible live pairs.
            if heap.len() > remaining * (remaining - 1) {
                heap.retain(|Reverse(p)| {
                    active[p.a] && active[p.b] && version[p.a] == p.va && version[p.b] == p.vb
                });
            }
            for (k, &is_active) in active.iter().enumerate() {
                if k == a || !is_active {
                    continue;
                }
                let (x, y) = if a < k { (a, k) } else { (k, a) };
                let merged = groups[x].merged_cost(&groups[y]);
                let delta = pair_delta(&groups[x], &groups[y], merged);
                if delta < 0.0 {
                    heap.push(Reverse(Pair {
                        delta,
                        a: x,
                        b: y,
                        va: version[x],
                        vb: version[y],
                    }));
                }
            }
        }
        groups
            .into_iter()
            .enumerate()
            .filter(|(id, _)| active[*id])
            .map(|(_, group)| group)
            .collect()
    }
    let n = histograms.len();
    if n == 0 {
        return None;
    }
    let totals: Vec<usize> = histograms.iter().map(|row| row.iter().sum()).collect();
    let mut groups: Vec<Group> = Vec::with_capacity(n);
    for (id, row) in histograms.iter().enumerate() {
        groups.push(Group {
            hist: row.clone(),
            occupied: Occupied::new(row),
            total: totals[id],
            cost: population_cost(row),
            size: 1,
            members: vec![id],
        });
    }
    let mut next = Vec::with_capacity(groups.len());
    while !groups.is_empty() {
        let take = groups.len().min(64);
        let chunk: Vec<Group> = groups.drain(..take).collect();
        next.extend(merge_batch(chunk));
    }
    let groups = if next.len() > 1 {
        merge_batch(next)
    } else {
        next
    };
    let cluster_count = groups.len();
    let mut symbols = vec![0_usize; n];
    for (index, group) in groups.iter().enumerate() {
        for &member in &group.members {
            symbols[member] = index;
        }
    }
    let out_cost: Vec<f64> = groups
        .iter()
        .map(|group| population_cost(&group.hist))
        .collect();
    let histogram_len = histograms.first().map_or(0, Vec::len);
    let out_hist: Vec<Vec<usize>> = groups.into_iter().map(|group| group.hist).collect();
    let out_totals: Vec<usize> = out_hist
        .iter()
        .map(|histogram| histogram.iter().sum())
        .collect();
    let mut reassigned = vec![0_usize; n];
    let mut previous = if n == 0 { 0 } else { symbols[0] };
    for (id, row) in histograms.iter().enumerate() {
        let mut best = previous;
        let mut best_bits = if totals[id] == 0 {
            0.0
        } else {
            merged_population_cost(row, &out_hist[best], totals[id] + out_totals[best])
                - out_cost[best]
        };
        for cluster in 0..cluster_count {
            if cluster == best {
                continue;
            }
            let bits = if totals[id] == 0 {
                0.0
            } else {
                merged_population_cost(row, &out_hist[cluster], totals[id] + out_totals[cluster])
                    - out_cost[cluster]
            };
            if bits < best_bits {
                best_bits = bits;
                best = cluster;
            }
        }
        reassigned[id] = best;
        previous = best;
    }
    let mut rebuilt = vec![vec![0_usize; histogram_len]; cluster_count];
    for (id, row) in histograms.iter().enumerate() {
        let dst = &mut rebuilt[reassigned[id]];
        for (target, &count) in dst.iter_mut().zip(row) {
            *target += count;
        }
    }
    let mut remap = vec![usize::MAX; cluster_count];
    let mut out_groups = Vec::new();
    let mut map = vec![0_u8; n];
    for id in 0..n {
        let cluster = reassigned[id];
        if remap[cluster] == usize::MAX {
            remap[cluster] = out_groups.len();
            out_groups.push(rebuilt[cluster].clone());
        }
        map[id] = remap[cluster] as u8;
    }
    Some((map, out_groups))
}

pub(super) fn cluster_histograms_candidates(
    histograms: Vec<Vec<usize>>,
    include_pairwise: bool,
) -> Vec<Clusters> {
    let (map, groups) = greedy_cluster_histograms(&histograms);
    let primary = (map, groups);
    let mut candidates = vec![primary.clone()];
    if primary.1.len() > 1 {
        let (remapped_map, remapped_groups) =
            remap_cluster_histograms(&histograms, primary.1.clone());
        let remapped = (remapped_map, remapped_groups);
        if remapped != primary {
            candidates.push(remapped);
        }
    }
    if include_pairwise
        && histograms.len() <= 256
        && let Some(combined) = combines_cluster_histograms(&histograms)
        && !candidates.contains(&combined)
    {
        candidates.push(combined);
    }
    candidates
}

pub(super) fn cluster(histograms: Vec<Vec<usize>>) -> Option<(Vec<u8>, Vec<Vec<usize>>)> {
    let (map, groups) = greedy_cluster_histograms(&histograms);
    (groups.len() > 1).then_some((map, groups))
}

fn population_cost(histogram: &[usize]) -> f64 {
    population_cost_by(
        histogram.len(),
        histogram.iter().sum(),
        |i| histogram[i],
        None,
    )
}

fn merged_population_cost(left: &[usize], right: &[usize], total: usize) -> f64 {
    debug_assert_eq!(left.len(), right.len());
    population_cost_by(left.len(), total, |i| left[i] + right[i], None)
}

fn population_cost_by(
    len: usize,
    total: usize,
    frequency: impl Fn(usize) -> usize,
    occupied: Option<(&Occupied, &Occupied)>,
) -> f64 {
    const ONE: f64 = 12.0;
    const TWO: f64 = 20.0;
    const THREE: f64 = 28.0;
    const FOUR: f64 = 37.0;
    if total == 0 {
        return ONE;
    }
    let table = log2_table();
    let total_log = fast_log2(total, table);
    let mut nonzero_count = 0_usize;
    let mut first = [0_usize; 4];
    let mut bits = 0.0_f64;
    let mut max_depth = 1_usize;
    let mut depth_histo = [0_usize; CODE_LENGTH_CODES];
    let mut index = 0_usize;
    while index < len {
        let count = frequency(index);
        if count > 0 {
            if nonzero_count < 4 {
                first[nonzero_count] = count;
            }
            nonzero_count += 1;
            let log2p = total_log - fast_log2(count, table);
            bits += count as f64 * log2p;
            let depth = (log2p + 0.5) as usize;
            let depth = depth.min(15);
            max_depth = max_depth.max(depth);
            depth_histo[depth] += 1;
            index += 1;
        } else {
            let start = index;
            index += 1;
            if let Some((a, b)) = occupied {
                index = a.next_in_union(b, index).unwrap_or(len);
            } else {
                while index < len && frequency(index) == 0 {
                    index += 1;
                }
            }
            // Trailing zeros cost nothing; interior runs affect tree pricing.
            if index == len {
                break;
            }
            let reps = index - start;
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
    match nonzero_count {
        0 | 1 => ONE,
        2 => TWO + total as f64,
        3 => {
            let a = first[0];
            let b = first[1];
            let c = first[2];
            THREE + (2 * (a + b + c) - a.max(b).max(c)) as f64
        }
        4 => {
            first.sort_unstable_by(|a, b| b.cmp(a));
            let h23 = first[2] + first[3];
            let hmax = h23.max(first[0]);
            FOUR + (3 * h23 + 2 * (first[0] + first[1]) - hmax) as f64
        }
        _ => bits + (18 + 2 * max_depth) as f64 + estimate_entropy(&depth_histo),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BlockSplitEncoding, BlockTypeCodeCalculator, block_length_code, fast_log2, log2_table,
        move_to_front_transform, run_length_code_zeros, split_commands, split_contextual_literals,
        split_distances, split_literals,
    };

    #[test]
    fn sparse_merge_cost_matches_dense_pricing_after_each_union() {
        for width in [64, 65, 256, 704] {
            let mut left = vec![0; width];
            let mut occupied = super::Occupied::new(&left);
            for step in [257, 127, 64, 19, 5, 1] {
                let mut right = vec![0; width];
                for i in (step % width..width).step_by(step) {
                    right[i] = i + 1;
                }
                if step % 2 == 0 {
                    right[width - 1] += 1;
                }
                let other = super::Occupied::new(&right);
                let total = left.iter().chain(&right).sum();
                assert_eq!(
                    super::population_cost_by(
                        width,
                        total,
                        |i| left[i] + right[i],
                        Some((&occupied, &other))
                    ),
                    super::merged_population_cost(&left, &right, total)
                );
                occupied.include(&other);
                for (a, b) in left.iter_mut().zip(right) {
                    *a += b;
                }
            }
        }
    }

    #[test]
    fn combined_clustering_inherits_zero_context_and_canonicalizes() {
        let histograms = vec![vec![5, 0, 0], vec![0, 0, 0], vec![0, 0, 0], vec![0, 4, 0]];
        let (map, groups) = super::combines_cluster_histograms(&histograms).unwrap();
        assert_eq!(map, vec![0, 0, 0, 1]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0][0], 5);
        assert_eq!(groups[1][1], 4);
    }

    #[test]
    fn greedy_splitter_keeps_uniform_literals_together() {
        let result = split_literals(&[b'a'; 4096]);
        assert_eq!(result.split.num_types, 1);
        assert_eq!(result.histograms.len(), 1);
        assert_eq!(result.histograms[0][usize::from(b'a')], 4096);
    }

    #[test]
    fn greedy_splitter_separates_high_gain_literal_regions() {
        let mut data = Vec::with_capacity(1024);
        data.extend((0..512).map(|index| if index & 1 == 0 { b'a' } else { b'b' }));
        data.extend((0..512).map(|index| if index & 1 == 0 { b'y' } else { b'z' }));
        let result = split_literals(&data);
        assert!(result.split.num_types >= 2);
        assert!(result.split.lengths.iter().sum::<usize>() >= data.len());
        assert_eq!(result.split.types.len(), result.split.lengths.len());
    }

    #[test]
    fn contextual_splitter_keeps_one_histogram_per_context_and_type() {
        let data = (0..1024)
            .map(|index| (b'a' + (index & 1) as u8, (index & 1) as u8))
            .collect::<Vec<_>>();
        let result = split_contextual_literals(&data, 2);
        assert_eq!(result.histograms.len(), result.split.num_types * 2);
        assert_eq!(
            result.histograms.iter().flatten().sum::<usize>(),
            data.len()
        );
    }

    #[test]
    fn command_and_distance_slice_adapters_match_stream_counts() {
        let commands = split_commands(&[1, 2, 3, 4]);
        assert_eq!(commands.histograms.iter().flatten().sum::<usize>(), 4);
        let distances = split_distances(&[0, 1, 2], 64);
        assert_eq!(distances.histograms.iter().flatten().sum::<usize>(), 3);
    }

    #[test]
    fn reference_block_type_codes_match_history_rules() {
        let mut calculator = BlockTypeCodeCalculator::new();
        assert_eq!(calculator.next(0), 0);
        assert_eq!(calculator.next(1), 1);
        assert_eq!(calculator.next(0), 0);
        assert_eq!(calculator.next(3), 5);
    }

    #[test]
    fn block_length_prefixes_cover_boundaries() {
        let first = block_length_code(1);
        assert_eq!(first.symbol, 0);
        assert_eq!(first.extra, 0);
        let boundary = block_length_code(16625);
        assert_eq!(boundary.symbol, 25);
        assert_eq!(boundary.extra, 0);
        let maximum = block_length_code(1 << 24);
        assert_eq!(maximum.symbol, 25);
    }

    #[test]
    fn split_encoding_accepts_single_type() {
        let result = split_literals(&[b'a'; 1024]);
        let encoding = BlockSplitEncoding::new(result.split).unwrap();
        assert_eq!(encoding.num_types(), 1);
    }

    #[test]
    fn cached_log2_matches_direct_values() {
        let table = log2_table();
        for value in 0..table.len() {
            let expected = if value == 0 {
                0.0
            } else {
                (value as f64).log2()
            };
            assert_eq!(fast_log2(value, table), expected);
        }
    }

    #[test]
    fn context_map_transform_matches_reference_shape() {
        let mut transformed = move_to_front_transform(&[0, 0, 1, 1, 0, 0, 0, 0]);
        let max_prefix = run_length_code_zeros(&mut transformed);
        assert!(max_prefix > 0);
        assert!(!transformed.is_empty());
    }
    #[test]
    fn block_switch_bits_match_cursor_writes() {
        let split = super::BlockSplit {
            types: vec![0, 1, 0, 1],
            lengths: vec![10, 5, 7, 5],
            num_types: 2,
        };
        let encoding = super::BlockSplitEncoding::new(split).unwrap();
        let mut header = super::BitWriter::default();
        encoding.write_header(&mut header);
        let header_bits = header.bit_len();
        for symbols in 0..=27 {
            let mut writer = super::BitWriter::default();
            encoding.write_header(&mut writer);
            let mut cursor = encoding.cursor();
            for _ in 0..symbols {
                cursor.before_symbol(&mut writer);
            }
            assert_eq!(
                encoding.switch_bits(symbols),
                writer.bit_len() - header_bits,
                "symbols={symbols}"
            );
        }
    }
}
