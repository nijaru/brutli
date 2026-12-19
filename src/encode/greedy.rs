mod block_split;
mod literal_context;

use block_split::{
    BlockCursor, BlockSplitEncoding, GreedyBlockSplitter, HqKind, SplitResult,
    cluster_histograms_candidates, hq_split_symbols_variants, write_context_map,
    write_trivial_context_map,
};

use crate::decode::context::LiteralContextMode;

use super::bit_writer::BitWriter;
use super::command::{ExplicitCommand, InsertCommand};
use super::distance::{DistanceCode, RecentDistances, alphabet_size};
use super::match_finder::{MatchCommand, MatchFinder, create_backward_references};
use super::optimal;
use super::prefix_code::PrefixEncoding;
use super::{
    COMMAND_ALPHABET_SIZE, EncoderConfig, LITERAL_ALPHABET_SIZE, MAX_META_BLOCK_SIZE,
    is_mostly_utf8, literal_context_id, nibbles_for_length, write_compressed_metablock_header,
    write_final_empty_metablock, write_simple_compressed_header, write_uncompressed_metablock,
    write_window_bits,
};

const CONTEXT_SAMPLE_STRIDE: usize = 4096;
const CONTEXT_SAMPLE_LENGTH: usize = 64;
const COMPLEX_CONTEXT_MIN_SIZE: usize = 1 << 20;
const CONTEXT_SAVINGS_THRESHOLD: f64 = 0.2;
// Small inputs can reprice distinctly better with and without per-context
// literal costs; evaluating both parses is cheap below this size.
const DUAL_PARSE_LIMIT: usize = 96 * 1024;
// Literal-only candidates help small, poorly compressible chunks where a
// single insert with contextual literal trees beats match parsing.
const LITERAL_ONLY_MIN_SIZE: usize = 512;
const LITERAL_ONLY_MAX_SIZE: usize = 16 * 1024;
// Wide-first quality 11 passes pay off when a non-UTF8 chunk is large enough
// that the narrow first pass leaves too many matches undiscovered and skews
// the reprice model for the wide pass. Smaller and text chunks keep the
// faster narrow+wide trajectory.
const WIDE_FIRST_Q11_MIN_SIZE: usize = 4 << 20;

const NO_LITERAL_CONTEXT_MAP: [u8; 64] = [0; 64];
const SIMPLE_UTF8_CONTEXT_MAP: [u8; 64] = [
    0, 0, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
const CONTINUATION_CONTEXT_MAP: [u8; 64] = [
    1, 1, 2, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
const COMPLEX_UTF8_CONTEXT_MAP: [u8; 64] = [
    11, 11, 12, 12, 0, 0, 0, 0, 1, 1, 9, 9, 2, 2, 2, 2, 1, 1, 1, 1, 8, 3, 3, 3, 1, 1, 1, 1, 2, 2,
    2, 2, 8, 4, 4, 4, 8, 7, 4, 4, 8, 0, 0, 0, 3, 3, 3, 3, 5, 5, 10, 5, 5, 5, 10, 5, 6, 6, 6, 6, 6,
    6, 6, 6,
];

#[derive(Debug, Clone, Copy)]
struct EncodedMatch {
    insert_start: u32,
    insert_length: u32,
    command: ExplicitCommand,
    distance: Option<DistanceCode>,
    distance_context: u8,
}

#[inline(always)]
fn encode_match(
    parsed: &MatchCommand,
    direct_distance_codes: u16,
    distance_postfix_bits: u8,
) -> EncodedMatch {
    let command = ExplicitCommand::for_insert_and_copy_code(
        parsed.insert_length as usize,
        parsed.copy_length_code as usize,
        parsed.distance_code == 0,
    );
    let distance = command.requires_distance().then(|| {
        DistanceCode::for_code(
            parsed.distance_code as usize,
            direct_distance_codes,
            distance_postfix_bits,
        )
    });
    EncodedMatch {
        insert_start: parsed.insert_start,
        insert_length: parsed.insert_length,
        command,
        distance,
        distance_context: match parsed.copy_length_code {
            2 => 0,
            3 => 1,
            4 => 2,
            _ => 3,
        },
    }
}

#[inline(always)]
fn increment_frequency(frequencies: &mut [usize], symbol: usize) {
    debug_assert!(symbol < frequencies.len());
    // SAFETY: callers only pass symbols within the alphabet-sized table.
    unsafe {
        *frequencies.get_unchecked_mut(symbol) += 1;
    }
}

#[inline(always)]
fn add_literal_frequencies(frequencies: &mut [usize], bytes: &[u8]) {
    debug_assert_eq!(frequencies.len(), usize::from(LITERAL_ALPHABET_SIZE));
    for &byte in bytes {
        increment_frequency(frequencies, usize::from(byte));
    }
}

#[derive(Debug)]
struct LiteralContextPlan {
    count: usize,
    map: [u8; 64],
    mode: LiteralContextMode,
}

#[derive(Clone)]
struct GreedySplits {
    literal: SplitResult,
    command: SplitResult,
    distance: SplitResult,
}

/// A candidate parse and its single-tree and block-split encodings.
/// Command positions are absolute within the supplied input.
struct EncodingBundle {
    config: EncoderConfig,
    // Empty for one tree per block type; otherwise 64 tree IDs per type.
    literal_map: Vec<u8>,
    // Empty for one tree per distance block type; otherwise 4 tree IDs per type.
    distance_map: Vec<u8>,
    literal_mode: LiteralContextMode,
    commands: Vec<EncodedMatch>,
    tail_start: usize,
    tail_command: Option<InsertCommand>,
    distance_alphabet: u16,
    literal_code: PrefixEncoding,
    command_code: PrefixEncoding,
    distance_code: PrefixEncoding,
    literal_frequencies: Vec<usize>,
    command_frequencies: Vec<usize>,
    distance_frequencies: Vec<usize>,
    splits: GreedySplits,
}

struct SplitEncoding {
    literal_codes: Vec<PrefixEncoding>,
    command_codes: Vec<PrefixEncoding>,
    distance_codes: Vec<PrefixEncoding>,
    literal_split: BlockSplitEncoding,
    command_split: BlockSplitEncoding,
    distance_split: BlockSplitEncoding,
}

/// Large non-UTF8 chunks start quality 11 with the wide refinement search so
/// their first parse is already close to the final command distribution.
fn uses_wide_q11_passes(chunk_length: usize, chunk: &[u8]) -> bool {
    chunk_length >= WIDE_FIRST_Q11_MIN_SIZE && !super::is_mostly_utf8(chunk)
}

/// Builds the histograms, block splits, and prefix codes for the chunk
/// `[chunk_start, input.len())` of the stream `input`. `commands` holds the
/// parse results for that range; the pending literal run `[tail_start,
/// input.len())` becomes the trailing insert-only command. An empty command
/// slice builds a literal-only bundle covering `[tail_start, input.len())`.
fn build_bundle(
    input: &[u8],
    chunk_start: usize,
    config: EncoderConfig,
    commands: &[MatchCommand],
    tail_start: usize,
) -> Option<EncodingBundle> {
    let chunk_end = input.len();
    debug_assert!(chunk_start < chunk_end);
    debug_assert!(chunk_start <= tail_start && tail_start <= chunk_end);
    debug_assert!(!commands.is_empty() || tail_start < chunk_end);

    let single_tree = config.quality() < 4;
    let mut literal_context = if single_tree {
        LiteralContextPlan {
            count: 1,
            map: NO_LITERAL_CONTEXT_MAP,
            mode: LiteralContextMode::Utf8,
        }
    } else {
        choose_q5_literal_context(&input[chunk_start..], config.quality())
    };
    if config.quality() >= 10 && !is_mostly_utf8(&input[chunk_start..]) {
        literal_context.mode = LiteralContextMode::Signed;
    }
    let direct_distance_codes = config.direct_distance_codes();
    let distance_postfix_bits = config.distance_postfix_bits();
    let distance_alphabet = alphabet_size(direct_distance_codes, distance_postfix_bits);
    let tail_length = chunk_end - tail_start;
    let literal_count = commands
        .iter()
        .map(|command| command.insert_length as usize)
        .sum::<usize>()
        + tail_length;
    let command_count = commands.len() + usize::from(tail_length != 0);
    let mut distance_count = if single_tree {
        0
    } else {
        commands
            .iter()
            .filter(|parsed| {
                ExplicitCommand::for_insert_and_copy_code(
                    parsed.insert_length as usize,
                    parsed.copy_length_code as usize,
                    parsed.distance_code == 0,
                )
                .requires_distance()
            })
            .count()
    };

    let mut literal_splitter = (!single_tree).then(|| {
        if literal_context.count == 1 {
            GreedyBlockSplitter::literals(literal_count)
        } else {
            GreedyBlockSplitter::contextual_literals(literal_context.count, literal_count)
        }
    });
    let mut command_splitter = (!single_tree).then(|| GreedyBlockSplitter::commands(command_count));
    let mut distance_splitter = (!single_tree)
        .then(|| GreedyBlockSplitter::distances(usize::from(distance_alphabet), distance_count));

    let mut literal_frequencies = vec![0_usize; usize::from(LITERAL_ALPHABET_SIZE)];
    let mut command_frequencies = vec![0_usize; usize::from(COMMAND_ALPHABET_SIZE)];
    let mut distance_frequencies = vec![0_usize; usize::from(distance_alphabet)];
    let mut encoded = Vec::with_capacity(commands.len());

    if single_tree {
        for parsed in commands {
            let match_encoding = encode_match(parsed, direct_distance_codes, distance_postfix_bits);
            increment_frequency(
                &mut command_frequencies,
                usize::from(match_encoding.command.symbol),
            );
            if let Some(distance) = match_encoding.distance {
                distance_count += 1;
                increment_frequency(&mut distance_frequencies, usize::from(distance.symbol));
            }
            let start = parsed.insert_start as usize;
            let end = start + parsed.insert_length as usize;
            add_literal_frequencies(&mut literal_frequencies, &input[start..end]);
            encoded.push(match_encoding);
        }
    } else {
        for parsed in commands {
            let match_encoding = encode_match(parsed, direct_distance_codes, distance_postfix_bits);
            increment_frequency(
                &mut command_frequencies,
                usize::from(match_encoding.command.symbol),
            );
            if let Some(splitter) = command_splitter.as_mut() {
                splitter.add_symbol(usize::from(match_encoding.command.symbol));
            }
            if let Some(distance) = match_encoding.distance {
                increment_frequency(&mut distance_frequencies, usize::from(distance.symbol));
                if let Some(splitter) = distance_splitter.as_mut() {
                    splitter.add_symbol(usize::from(distance.symbol));
                }
            }
            let start = parsed.insert_start as usize;
            let end = start + parsed.insert_length as usize;
            if let Some(splitter) = literal_splitter.as_mut() {
                collect_literals(
                    input,
                    start,
                    end,
                    &literal_context,
                    &mut literal_frequencies,
                    splitter,
                );
            } else {
                add_literal_frequencies(&mut literal_frequencies, &input[start..end]);
            }
            encoded.push(match_encoding);
        }
    }

    let tail_command = if tail_length == 0 {
        None
    } else {
        let command = InsertCommand::for_length(tail_length);
        increment_frequency(&mut command_frequencies, usize::from(command.symbol));
        if let Some(splitter) = command_splitter.as_mut() {
            splitter.add_symbol(usize::from(command.symbol));
        }
        if let Some(splitter) = literal_splitter.as_mut() {
            collect_literals(
                input,
                tail_start,
                chunk_end,
                &literal_context,
                &mut literal_frequencies,
                splitter,
            );
        } else {
            add_literal_frequencies(&mut literal_frequencies, &input[tail_start..chunk_end]);
        }
        Some(command)
    };

    let single_splits = single_tree.then(|| GreedySplits {
        literal: SplitResult::single_block(literal_count, vec![literal_frequencies.clone()]),
        command: SplitResult::single_block(command_count, vec![command_frequencies.clone()]),
        distance: SplitResult::single_block(distance_count, vec![distance_frequencies.clone()]),
    });
    let split_splits = || GreedySplits {
        literal: literal_splitter
            .take()
            .expect("split bundle has a literal splitter")
            .finish(),
        command: command_splitter
            .take()
            .expect("split bundle has a command splitter")
            .finish(),
        distance: distance_splitter
            .take()
            .expect("split bundle has a distance splitter")
            .finish(),
    };

    seed_empty_histogram(&mut literal_frequencies);
    seed_empty_histogram(&mut distance_frequencies);

    let optimize = config.quality() >= 4;
    let literal_code = if optimize {
        PrefixEncoding::from_histogram(&literal_frequencies)?
    } else {
        PrefixEncoding::from_frequencies(&literal_frequencies)?
    };
    let command_code = if optimize {
        PrefixEncoding::from_histogram(&command_frequencies)?
    } else {
        PrefixEncoding::from_frequencies(&command_frequencies)?
    };
    let distance_code = if optimize {
        PrefixEncoding::from_histogram(&distance_frequencies)?
    } else {
        PrefixEncoding::from_frequencies(&distance_frequencies)?
    };
    let splits = single_splits.unwrap_or_else(split_splits);

    Some(EncodingBundle {
        config,
        literal_map: literal_context.expand(splits.literal.histograms.len()),
        distance_map: Vec::new(),
        literal_mode: literal_context.mode,
        commands: encoded,
        tail_start,
        tail_command,
        distance_alphabet,
        literal_code,
        command_code,
        distance_code,
        literal_frequencies,
        command_frequencies,
        distance_frequencies,
        splits,
    })
}

impl EncodingBundle {
    /// Exact bit cost of the single-tree metablock: header, trees (measured by
    /// serializing them), and data (measured from the frequency tables).
    fn single_body_bits(&self, is_last: bool, length: usize) -> usize {
        let mut writer = BitWriter::default();
        write_compressed_metablock_header(&mut writer, length, is_last);
        write_simple_compressed_header(
            &mut writer,
            self.config.direct_distance_codes(),
            self.config.distance_postfix_bits(),
        );
        self.literal_code
            .write_tree(&mut writer, LITERAL_ALPHABET_SIZE);
        self.command_code
            .write_tree(&mut writer, COMMAND_ALPHABET_SIZE);
        self.distance_code
            .write_tree(&mut writer, self.distance_alphabet);

        let mut bits = writer.bit_len();
        bits += self.literal_code.data_bits(&self.literal_frequencies);
        bits += self.command_code.data_bits(&self.command_frequencies);
        bits += self.distance_code.data_bits(&self.distance_frequencies);
        for encoded in &self.commands {
            bits += usize::from(encoded.command.extra_bit_count());
            if let Some(distance) = encoded.distance {
                bits += usize::from(distance.extra_bit_count());
            }
        }
        if let Some(command) = self.tail_command {
            bits += usize::from(command.extra_bit_count());
        }
        bits
    }

    fn write_single(&self, writer: &mut BitWriter, input: &[u8], is_last: bool, length: usize) {
        write_compressed_metablock_header(writer, length, is_last);
        write_simple_compressed_header(
            writer,
            self.config.direct_distance_codes(),
            self.config.distance_postfix_bits(),
        );
        self.literal_code.write_tree(writer, LITERAL_ALPHABET_SIZE);
        self.command_code.write_tree(writer, COMMAND_ALPHABET_SIZE);
        self.distance_code
            .write_tree(writer, self.distance_alphabet);

        for encoded in &self.commands {
            let (extra, bits) = encoded.command.packed_extra();
            self.command_code
                .write_symbol_extra(writer, encoded.command.symbol, extra, bits);
            let start = encoded.insert_start as usize;
            write_literal_slice(
                writer,
                &self.literal_code,
                &input[start..start + encoded.insert_length as usize],
            );
            if let Some(distance) = encoded.distance {
                let (extra, bits) = distance.packed_extra();
                self.distance_code
                    .write_symbol_extra(writer, distance.symbol, extra, bits);
            }
        }

        if let Some(command) = self.tail_command {
            let (extra, bits) = command.packed_extra();
            self.command_code
                .write_symbol_extra(writer, command.symbol, extra, bits);
            write_literal_slice(writer, &self.literal_code, &input[self.tail_start..]);
        }
    }

    fn prepare_split(&self) -> Option<SplitEncoding> {
        let GreedySplits {
            literal: literal_result,
            command: command_result,
            distance: distance_result,
        } = &self.splits;
        let optimize = self.config.quality() >= 4;
        let literal_codes = if literal_result.histograms.len() == 1 && self.literal_map.is_empty() {
            vec![self.literal_code.clone()]
        } else {
            prefix_codes(&literal_result.histograms, LITERAL_ALPHABET_SIZE, optimize)?
        };
        let command_codes = if command_result.histograms.len() == 1 {
            vec![self.command_code.clone()]
        } else {
            prefix_codes(&command_result.histograms, COMMAND_ALPHABET_SIZE, optimize)?
        };
        let distance_codes = if distance_result.histograms.len() == 1 {
            vec![self.distance_code.clone()]
        } else {
            prefix_codes(
                &distance_result.histograms,
                self.distance_alphabet,
                optimize,
            )?
        };
        let literal_split = BlockSplitEncoding::new(literal_result.split.clone())?;
        let command_split = BlockSplitEncoding::new(command_result.split.clone())?;
        let distance_split = BlockSplitEncoding::new(distance_result.split.clone())?;
        Some(SplitEncoding {
            literal_codes,
            command_codes,
            distance_codes,
            literal_split,
            command_split,
            distance_split,
        })
    }

    fn write_split_header_and_trees(
        &self,
        writer: &mut BitWriter,
        encoding: &SplitEncoding,
        is_last: bool,
        length: usize,
    ) -> Option<()> {
        write_compressed_metablock_header(writer, length, is_last);
        encoding.literal_split.write_header(writer);
        encoding.command_split.write_header(writer);
        encoding.distance_split.write_header(writer);
        writer.write_bits(u64::from(self.config.distance_postfix_bits()), 2); // NPOSTFIX
        // The wire field stores NDIRECT >> NPOSTFIX.
        writer.write_bits(
            u64::from(self.config.direct_distance_codes() >> self.config.distance_postfix_bits()),
            4,
        ); // NDIRECT
        for _ in 0..encoding.literal_split.num_types() {
            writer.write_bits(self.literal_mode as u64, 2);
        }
        if self.literal_map.is_empty() {
            write_trivial_context_map(writer, encoding.literal_codes.len(), 6)?;
        } else {
            write_context_map(writer, &self.literal_map, encoding.literal_codes.len())?;
        }
        if self.distance_map.is_empty() {
            write_trivial_context_map(writer, encoding.distance_codes.len(), 2)?;
        } else {
            write_context_map(writer, &self.distance_map, encoding.distance_codes.len())?;
        }

        for code in &encoding.literal_codes {
            code.write_tree(writer, LITERAL_ALPHABET_SIZE);
        }
        for code in &encoding.command_codes {
            code.write_tree(writer, COMMAND_ALPHABET_SIZE);
        }
        for code in &encoding.distance_codes {
            code.write_tree(writer, self.distance_alphabet);
        }
        Some(())
    }

    fn split_data_bits(&self, encoding: &SplitEncoding) -> usize {
        let GreedySplits {
            literal: literal_result,
            command: command_result,
            distance: distance_result,
        } = &self.splits;
        let literal_symbol_bits = encoding
            .literal_codes
            .iter()
            .zip(&literal_result.histograms)
            .map(|(code, histogram)| code.data_bits(histogram))
            .sum::<usize>();
        let command_symbol_bits = encoding
            .command_codes
            .iter()
            .zip(&command_result.histograms)
            .map(|(code, histogram)| code.data_bits(histogram))
            .sum::<usize>();
        let distance_symbol_bits = encoding
            .distance_codes
            .iter()
            .zip(&distance_result.histograms)
            .map(|(code, histogram)| code.data_bits(histogram))
            .sum::<usize>();
        let literal_count = literal_result
            .histograms
            .iter()
            .map(|histogram| histogram.iter().sum::<usize>())
            .sum::<usize>();
        let command_count = command_result
            .histograms
            .iter()
            .map(|histogram| histogram.iter().sum::<usize>())
            .sum::<usize>();
        let distance_count = distance_result
            .histograms
            .iter()
            .map(|histogram| histogram.iter().sum::<usize>())
            .sum::<usize>();
        let mut extras = 0_usize;
        for encoded in &self.commands {
            extras += usize::from(encoded.command.extra_bit_count());
            if let Some(distance) = encoded.distance {
                extras += usize::from(distance.extra_bit_count());
            }
        }
        if let Some(command) = self.tail_command {
            extras += usize::from(command.extra_bit_count());
        }
        literal_symbol_bits
            + command_symbol_bits
            + distance_symbol_bits
            + extras
            + encoding.literal_split.switch_bits(literal_count)
            + encoding.command_split.switch_bits(command_count)
            + encoding.distance_split.switch_bits(distance_count)
    }

    fn write_split_data(&self, writer: &mut BitWriter, input: &[u8], encoding: &SplitEncoding) {
        let mut literal_cursor = encoding.literal_split.cursor();
        let mut command_cursor = encoding.command_split.cursor();
        let mut distance_cursor = encoding.distance_split.cursor();
        for encoded in &self.commands {
            let command_tree = command_cursor.before_symbol(writer);
            let (extra, bits) = encoded.command.packed_extra();
            encoding.command_codes[command_tree].write_symbol_extra(
                writer,
                encoded.command.symbol,
                extra,
                bits,
            );
            write_split_literal_range(
                writer,
                &mut literal_cursor,
                &encoding.literal_codes,
                input,
                encoded.insert_start as usize,
                (encoded.insert_start + encoded.insert_length) as usize,
                LiteralModel {
                    map: &self.literal_map,
                    mode: self.literal_mode,
                },
            );
            if let Some(distance) = encoded.distance {
                let block_type = distance_cursor.before_symbol(writer);
                let distance_tree = if self.distance_map.is_empty() {
                    block_type
                } else {
                    usize::from(
                        self.distance_map[block_type * 4 + usize::from(encoded.distance_context)],
                    )
                };
                let (extra, bits) = distance.packed_extra();
                encoding.distance_codes[distance_tree].write_symbol_extra(
                    writer,
                    distance.symbol,
                    extra,
                    bits,
                );
            }
        }

        if let Some(command) = self.tail_command {
            let command_tree = command_cursor.before_symbol(writer);
            let (extra, bits) = command.packed_extra();
            encoding.command_codes[command_tree].write_symbol_extra(
                writer,
                command.symbol,
                extra,
                bits,
            );
            write_split_literal_range(
                writer,
                &mut literal_cursor,
                &encoding.literal_codes,
                input,
                self.tail_start,
                input.len(),
                LiteralModel {
                    map: &self.literal_map,
                    mode: self.literal_mode,
                },
            );
        }
    }

    #[cfg(test)]
    fn write_split(
        &self,
        writer: &mut BitWriter,
        input: &[u8],
        is_last: bool,
        length: usize,
    ) -> Option<()> {
        let encoding = self.prepare_split()?;
        self.write_split_header_and_trees(writer, &encoding, is_last, length)?;
        self.write_split_data(writer, input, &encoding);
        Some(())
    }

    /// Build the best high-quality block split, context map and tree layout for
    /// every category. Each category is chosen independently by exact wire cost
    /// (split headers and switches, context map, trees and data bits), then the
    /// combined split bundle is returned as a single candidate.
    fn high_quality_split_variants(&self, input: &[u8]) -> Vec<(Vec<u8>, Vec<u8>, GreedySplits)> {
        if self.config.quality() < 10 {
            return Vec::new();
        }
        let optimize = self.config.quality() >= 4;
        let command_symbols: Vec<u16> = self
            .commands
            .iter()
            .map(|command| command.command.symbol)
            .chain(self.tail_command.map(|command| command.symbol))
            .collect();
        let distance_entries: Vec<(u8, u16)> = self
            .commands
            .iter()
            .filter_map(|command| {
                command
                    .distance
                    .map(|distance| (command.distance_context, distance.symbol))
            })
            .collect();
        let distance_symbols: Vec<u16> =
            distance_entries.iter().map(|&(_, symbol)| symbol).collect();

        let mut command_candidates = vec![self.splits.command.clone()];
        let (hq_command, command_alternates) = hq_split_symbols_variants(
            &command_symbols,
            usize::from(COMMAND_ALPHABET_SIZE),
            self.config.quality(),
            HqKind::Command,
        );
        command_candidates.push(hq_command);
        command_candidates.extend(command_alternates);
        let mut chosen_command = self.splits.command.clone();
        let mut best_bits = None;
        for candidate in command_candidates {
            if let Some(bits) =
                category_model_bits(&[], &candidate, COMMAND_ALPHABET_SIZE, optimize, None, 0)
                && best_bits.is_none_or(|best| bits < best)
            {
                best_bits = Some(bits);
                chosen_command = candidate;
            }
        }

        let mut distance_candidates: Vec<(Vec<u8>, SplitResult)> = Vec::new();
        let mut add_distance_split = |split: &SplitResult| {
            distance_candidates.push((Vec::new(), split.clone()));
            if distance_entries.is_empty() {
                return;
            }
            let mut histograms =
                vec![vec![0; usize::from(self.distance_alphabet)]; split.split.num_types() * 4];
            for (&(context, symbol), block) in
                distance_entries.iter().zip(split.split.symbol_types())
            {
                histograms[block * 4 + usize::from(context)][usize::from(symbol)] += 1;
            }
            for (map, groups) in
                cluster_histograms_candidates(histograms, self.config.quality() >= 11)
            {
                distance_candidates.push((
                    map,
                    SplitResult {
                        split: split.split.clone(),
                        histograms: groups,
                    },
                ));
            }
        };
        add_distance_split(&self.splits.distance);
        let (hq_distance, distance_alternates) = hq_split_symbols_variants(
            &distance_symbols,
            usize::from(self.distance_alphabet),
            self.config.quality(),
            HqKind::Distance,
        );
        add_distance_split(&hq_distance);
        for alternate in &distance_alternates {
            add_distance_split(alternate);
        }
        let mut chosen_distance = self.splits.distance.clone();
        let mut chosen_distance_map = Vec::new();
        let mut best_bits = None;
        for (map, candidate) in distance_candidates {
            if let Some(bits) = category_model_bits(
                &map,
                &candidate,
                self.distance_alphabet,
                optimize,
                Some(2),
                0,
            ) && best_bits.is_none_or(|best| bits < best)
            {
                best_bits = Some(bits);
                chosen_distance = candidate;
                chosen_distance_map = map;
            }
        }

        let literal_count = self.literal_frequencies.iter().sum::<usize>();
        let mut chosen_literal = (self.literal_map.clone(), self.splits.literal.clone());
        if literal_count != 0 {
            let mut literal_candidates: Vec<(Vec<u8>, SplitResult)> = Vec::new();
            let mut add_literal_split = |split: &block_split::BlockSplit| {
                let mut histograms = vec![vec![0; 256]; split.num_types() * 64];
                for (position, block) in self
                    .literal_positions(input.len())
                    .zip(split.symbol_types())
                {
                    let context = super::literal_context_id(input, position, self.literal_mode);
                    histograms[block * 64 + context][usize::from(input[position])] += 1;
                }
                for (map, groups) in
                    cluster_histograms_candidates(histograms, self.config.quality() >= 11)
                {
                    literal_candidates.push((
                        map,
                        SplitResult {
                            split: split.clone(),
                            histograms: groups,
                        },
                    ));
                }
            };
            add_literal_split(&self.splits.literal.split);
            let data: Vec<u8> = self
                .literal_positions(input.len())
                .map(|position| input[position])
                .collect();
            let (literal_split, literal_alternates) =
                hq_split_symbols_variants(&data, 256, self.config.quality(), HqKind::Literal);
            add_literal_split(&literal_split.split);
            for alternate in &literal_alternates {
                add_literal_split(&alternate.split);
            }
            let mut best_bits = None;
            for (map, candidate) in literal_candidates {
                let header_bits = 2 * candidate.split.num_types();
                if let Some(bits) =
                    category_model_bits(&map, &candidate, 256, optimize, Some(6), header_bits)
                    && best_bits.is_none_or(|best| bits < best)
                {
                    best_bits = Some(bits);
                    chosen_literal = (map, candidate);
                }
            }
        }

        vec![(
            chosen_literal.0,
            chosen_distance_map,
            GreedySplits {
                literal: chosen_literal.1,
                command: chosen_command,
                distance: chosen_distance,
            },
        )]
    }

    /// Price the next parse from actual symbols, but choose the winner by
    /// serialization, including tree headers, context maps and block splits.
    /// Only the selected parse may advance the stream's distance cache.
    fn refine(
        self,
        input: &[u8],
        start: usize,
        initial: [usize; 4],
        is_last: bool,
        prefix_bits: usize,
    ) -> (Self, Option<[usize; 4]>) {
        let config = self.config;
        let small_input = input.len() <= DUAL_PARSE_LIMIT;
        let chunk_length = input.len() - start;
        let dual_parse = config.quality() == 11 && small_input;
        let passes: &[_] = match config.quality() {
            10 if small_input => &[optimal::Pass::Small],
            10 => &[optimal::Pass::Initial],
            11 if uses_wide_q11_passes(chunk_length, &input[start..]) => {
                &[optimal::Pass::Refine, optimal::Pass::Refine]
            }
            11 => &[optimal::Pass::Initial, optimal::Pass::Refine],
            _ => return (self, None),
        };
        let size = |bundle: &Self| bundle.best_body_bits(is_last, input.len() - start, prefix_bits);
        let prices = |bundle: &Self| {
            let mut costs = optimal::Costs::new(
                &bundle.literal_frequencies,
                &bundle.command_frequencies,
                &bundle.distance_frequencies,
            );
            if let Ok(map) = bundle.literal_map.as_slice().try_into() {
                costs.set_contexts(map, &bundle.splits.literal.histograms, bundle.literal_mode);
            }
            costs
        };
        let mut costs = prices(&self);
        if config.quality() >= 10 {
            let literals = self.literal_frequencies.iter().sum::<usize>();
            let commands = self.command_frequencies.iter().sum::<usize>();
            // Quality 11's contextual reprice already prices moderately
            // copy-heavy parses well; only smooth the strongly copy-heavy ones.
            let max_literal_ratio = if config.quality() == 10 { 135 } else { 100 };
            if literals * 100 <= commands * max_literal_ratio {
                costs.blend_command_prices();
            }
        }
        let mut best = self;
        let mut bits = size(&best);
        let mut distances = None;
        let mut alternate_costs = None;
        let literal_count: usize = best.literal_frequencies.iter().sum();
        let literal_only = if config.quality() >= 10
            && (LITERAL_ONLY_MIN_SIZE..=LITERAL_ONLY_MAX_SIZE).contains(&chunk_length)
            && literal_count * 2 >= chunk_length
            && let Some(mut candidate) = build_bundle(input, start, config, &[], start)
        {
            let mut candidate_bits = size(&candidate);
            let choose = |candidate: &mut Self, current: usize, (map, split)| {
                let old_map = std::mem::replace(&mut candidate.literal_map, map);
                let old_split = std::mem::replace(&mut candidate.splits.literal, split);
                let trial = size(candidate);
                if trial < current {
                    return trial;
                }
                candidate.literal_map = old_map;
                candidate.splits.literal = old_split;
                current
            };
            if let Some(global) = candidate.global_literals(input) {
                candidate_bits = choose(&mut candidate, candidate_bits, global);
            }
            if let Some(regional) = candidate.regional_literals(input) {
                candidate_bits = choose(&mut candidate, candidate_bits, regional);
            }
            for (map, distance_map, splits) in candidate.high_quality_split_variants(input) {
                let old_map = std::mem::replace(&mut candidate.literal_map, map);
                let old_distance_map = std::mem::replace(&mut candidate.distance_map, distance_map);
                let old_splits = std::mem::replace(&mut candidate.splits, splits);
                let trial = size(&candidate);
                if trial < candidate_bits {
                    candidate_bits = trial;
                } else {
                    candidate.literal_map = old_map;
                    candidate.distance_map = old_distance_map;
                    candidate.splits = old_splits;
                }
            }
            Some((candidate, candidate_bits))
        } else {
            None
        };
        for (pass_index, &pass) in passes.iter().enumerate() {
            let (parse, ring) = optimal::parse(input, start, config, initial, &costs, pass);
            if parse.commands.is_empty() {
                break;
            }
            let Some(mut candidate) =
                build_bundle(input, start, config, &parse.commands, parse.tail_start)
            else {
                break;
            };
            drop(parse);
            let mut candidate_bits = size(&candidate);
            let regional = candidate.regional_literals(input);
            let choose = |candidate: &mut Self, current: usize, (map, split)| {
                let old_map = std::mem::replace(&mut candidate.literal_map, map);
                let old_split = std::mem::replace(&mut candidate.splits.literal, split);
                let trial = size(candidate);
                if trial < current {
                    return trial;
                }
                candidate.literal_map = old_map;
                candidate.splits.literal = old_split;
                current
            };
            if let Some(global) = candidate.global_literals(input) {
                candidate_bits = choose(&mut candidate, candidate_bits, global);
            }
            // Reprice before regional selection: block switches are indexed by
            // literal count, which is not stable across alternative parses.
            if config.quality() == 11
                && (matches!(pass, optimal::Pass::Initial) || pass_index + 1 < passes.len())
            {
                let plain = || {
                    optimal::Costs::new(
                        &candidate.literal_frequencies,
                        &candidate.command_frequencies,
                        &candidate.distance_frequencies,
                    )
                };
                let compressible_utf8 = dual_parse
                    && super::is_mostly_utf8(input)
                    && candidate_bits * 4 < input.len() * 8;
                let context_rich = candidate.splits.literal.histograms.len() > 5;
                let plain_favored = compressible_utf8 && !context_rich;
                if plain_favored {
                    costs = plain();
                } else {
                    costs = prices(&candidate);
                    if !compressible_utf8
                        && dual_parse
                        && candidate.literal_map.len() == 64
                        && candidate.splits.literal.histograms.len() > 1
                    {
                        alternate_costs = Some(plain());
                    }
                }
            }
            if let Some(regional) = regional {
                candidate_bits = choose(&mut candidate, candidate_bits, regional);
            }
            if candidate_bits < bits {
                best = candidate;
                bits = candidate_bits;
                distances = Some(ring);
            }
        }
        if let Some(alternate_cost) = alternate_costs {
            let (parse, ring) = optimal::parse(
                input,
                start,
                config,
                initial,
                &alternate_cost,
                optimal::Pass::Refine,
            );
            if !parse.commands.is_empty()
                && let Some(mut candidate) =
                    build_bundle(input, start, config, &parse.commands, parse.tail_start)
            {
                drop(parse);
                let mut candidate_bits = size(&candidate);
                let regional = candidate.regional_literals(input);
                let choose = |candidate: &mut Self, current: usize, (map, split)| {
                    let old_map = std::mem::replace(&mut candidate.literal_map, map);
                    let old_split = std::mem::replace(&mut candidate.splits.literal, split);
                    let trial = size(candidate);
                    if trial < current {
                        return trial;
                    }
                    candidate.literal_map = old_map;
                    candidate.splits.literal = old_split;
                    current
                };
                if let Some(global) = candidate.global_literals(input) {
                    candidate_bits = choose(&mut candidate, candidate_bits, global);
                }
                if let Some(regional) = regional {
                    candidate_bits = choose(&mut candidate, candidate_bits, regional);
                }
                if candidate_bits < bits {
                    best = candidate;
                    bits = candidate_bits;
                    distances = Some(ring);
                }
            }
        }
        if let Some((candidate, candidate_bits)) = literal_only
            && candidate_bits < bits
        {
            best = candidate;
            bits = candidate_bits;
            distances = Some(initial);
        }
        for (map, distance_map, splits) in best.high_quality_split_variants(input) {
            let old_map = std::mem::replace(&mut best.literal_map, map);
            let old_distance_map = std::mem::replace(&mut best.distance_map, distance_map);
            let old_splits = std::mem::replace(&mut best.splits, splits);
            let trial = size(&best);
            if trial < bits {
                bits = trial;
            } else {
                best.literal_map = old_map;
                best.distance_map = old_distance_map;
                best.splits = old_splits;
            }
        }
        (best, distances)
    }

    /// Moderate chunks whose greedy parse has a tiny literal share but a
    /// compact command/distance alphabet (templated or structured data) can
    /// favor the fragment matcher's stable-distance parse over greedy short
    /// matches. The gate keeps fragment evaluation off normal inputs; callers
    /// still compare the serialized sizes before choosing.
    fn should_try_fragment_candidate(&self, input_len: usize) -> bool {
        const MIN_SIZE: usize = 32 * 1024;
        const MAX_SIZE: usize = 96 * 1024;
        let literal_count = self.literal_frequencies.iter().sum::<usize>();
        let command_symbols = self
            .command_frequencies
            .iter()
            .filter(|&&frequency| frequency != 0)
            .count();
        let distance_symbols = self
            .distance_frequencies
            .iter()
            .filter(|&&frequency| frequency != 0)
            .count();
        (MIN_SIZE..=MAX_SIZE).contains(&input_len)
            && literal_count * 10 < input_len
            && self.commands.len() >= 512
            && command_symbols <= 96
            && distance_symbols <= 36
    }

    // Context maps can select multiple trees even with one block type.
    fn has_split_candidate(&self) -> bool {
        !self.literal_map.is_empty()
            || !self.distance_map.is_empty()
            || self.splits.literal.split.num_types() != 1
            || self.splits.command.split.num_types() != 1
            || self.splits.distance.split.num_types() != 1
    }

    /// Exact body bit count chosen by `write_best` without serializing data.
    fn best_body_bits(&self, is_last: bool, length: usize, prefix_bits: usize) -> usize {
        let single_bits = self.single_body_bits(is_last, length);
        if !self.has_split_candidate() {
            return single_bits;
        }
        let single_bytes = (prefix_bits + single_bits).div_ceil(8);
        if let Some(encoding) = self.prepare_split() {
            let mut writer = BitWriter::default();
            if self
                .write_split_header_and_trees(&mut writer, &encoding, is_last, length)
                .is_some()
            {
                let split_bits = writer.bit_len() + self.split_data_bits(&encoding);
                let split_bytes = (prefix_bits + split_bits).div_ceil(8);
                if split_bytes < single_bytes {
                    return split_bits;
                }
            }
        }
        single_bits
    }

    /// Include the already-written prefix when rounding candidates to bytes.
    fn write_best(
        &self,
        writer: &mut BitWriter,
        input: &[u8],
        is_last: bool,
        length: usize,
        prefix_bits: usize,
    ) {
        if !self.has_split_candidate() {
            self.write_single(writer, input, is_last, length);
            return;
        }
        let single_bytes = (prefix_bits + self.single_body_bits(is_last, length)).div_ceil(8);
        if let Some(encoding) = self.prepare_split() {
            let start = writer.checkpoint();
            if self
                .write_split_header_and_trees(writer, &encoding, is_last, length)
                .is_some()
            {
                let split_bits = writer.bits_since(&start) + self.split_data_bits(&encoding);
                let split_bytes = (prefix_bits + split_bits).div_ceil(8);
                if split_bytes < single_bytes {
                    self.write_split_data(writer, input, &encoding);
                    return;
                }
            }
            writer.rewind(start);
        }
        self.write_single(writer, input, is_last, length);
    }
}

pub(super) fn try_compress(input: &[u8], config: EncoderConfig) -> Option<Vec<u8>> {
    if input.is_empty() || input.len() > MAX_META_BLOCK_SIZE {
        return None;
    }

    let parse = create_backward_references(
        input,
        config.quality(),
        config.max_backward_distance(),
        config.max_distance(),
        config.search_depth(),
        config.max_lazy_delays(),
    );
    if parse.commands.is_empty() {
        return None;
    }

    let bundle = build_bundle(input, 0, config, &parse.commands, parse.tail_start)?;
    drop(parse);
    let (bundle, _) = bundle.refine(
        input,
        0,
        RecentDistances::default().values(),
        true,
        window_header_bits(config.window_bits()),
    );

    #[cfg(test)]
    {
        let mut probe = BitWriter::default();
        bundle.write_single(&mut probe, input, true, input.len());
        assert_eq!(
            bundle.single_body_bits(true, input.len()),
            probe.bit_len(),
            "single-tree bit estimate must match serialized size"
        );
    }

    let header_bits = window_header_bits(config.window_bits());
    if config.quality() == 2 && bundle.should_try_fragment_candidate(input.len()) {
        let fragment = super::fragment::compress(input, config);
        let greedy_bytes = (header_bits + bundle.single_body_bits(true, input.len())).div_ceil(8);
        if fragment.len() < greedy_bytes {
            return Some(fragment);
        }
    }

    let mut writer = BitWriter::default();
    write_window_bits(&mut writer, config.window_bits());
    bundle.write_best(&mut writer, input, true, input.len(), header_bits);
    Some(writer.finish())
}

/// Emits one metablock covering the next chunk of `window` (starting at
/// `chunk_start`, capped at `MAX_META_BLOCK_SIZE`), appending the chosen form
/// to `writer` using `finder`'s persistent hash index and distance ring.
/// Returns the window-relative end of the emitted range. When the stored form
/// wins, the distance-cache snapshot is restored, mirroring upstream
/// `saved_dist_cache`.
pub(super) fn emit_chunk(
    window: &[u8],
    chunk_start: usize,
    finder: &mut MatchFinder,
    writer: &mut BitWriter,
    config: EncoderConfig,
    is_last: bool,
) -> usize {
    let chunk_end = (chunk_start + MAX_META_BLOCK_SIZE).min(window.len());
    let snapshot = finder.snapshot_distances();
    let parse = finder.parse_chunk(&window[..chunk_end], chunk_start);

    let length = chunk_end - chunk_start;
    let bundle = if parse.commands.is_empty() {
        None
    } else {
        build_bundle(
            &window[..chunk_end],
            chunk_start,
            config,
            &parse.commands,
            parse.tail_start,
        )
    };
    drop(parse);
    if let Some(bundle) = bundle {
        let (bundle, ring) = bundle.refine(&window[..chunk_end], chunk_start, snapshot, is_last, 0);
        let start = writer.checkpoint();
        bundle.write_best(writer, &window[..chunk_end], is_last, length, 0);
        if writer.bits_since(&start) < stored_chunk_bits(length) {
            if let Some(ring) = ring {
                finder.restore_distances(ring);
            }
            return chunk_end;
        }
        writer.rewind(start);
    }

    finder.restore_distances(snapshot);
    write_uncompressed_metablock(writer, &window[chunk_start..chunk_end]);
    if is_last {
        write_final_empty_metablock(writer);
    }
    chunk_end
}

/// Keep match history across metablocks. Stored chunks contribute history
/// but must not change the decoder's recent-distance ring.
pub(super) fn compress_stream(input: &[u8], config: EncoderConfig) -> Vec<u8> {
    debug_assert!(input.len() > MAX_META_BLOCK_SIZE);

    let mut finder = MatchFinder::new(
        config.quality(),
        config.max_backward_distance(),
        config.max_distance(),
        config.search_depth(),
        config.max_lazy_delays(),
    );
    let mut writer = BitWriter::default();
    write_window_bits(&mut writer, config.window_bits());
    let mut chunk_start = 0_usize;

    while chunk_start < input.len() {
        chunk_start = emit_chunk(
            input,
            chunk_start,
            &mut finder,
            &mut writer,
            config,
            chunk_start + MAX_META_BLOCK_SIZE >= input.len(),
        );
    }

    writer.finish()
}

/// Bit cost of a stored metablock: ISLAST + MNIBBLES + MLEN + ISUNCOMPRESSED,
/// zero-padded to a byte boundary, plus the raw data.
pub(super) fn stored_chunk_bits(length: usize) -> usize {
    let header = 4 + 4 * usize::from(nibbles_for_length(length));
    let padding = (8 - header % 8) % 8;
    header + padding + 8 * length
}

fn window_header_bits(window_bits: u8) -> usize {
    match window_bits {
        16 => 1,
        18..=24 => 4,
        17 => 7,
        10..=15 => 7,
        _ => panic!("RFC 7932 window bits must be in 10..=24"),
    }
}

fn choose_q5_literal_context(input: &[u8], quality: u8) -> LiteralContextPlan {
    if input.len() < CONTEXT_SAMPLE_LENGTH {
        return LiteralContextPlan {
            count: 1,
            map: NO_LITERAL_CONTEXT_MAP,
            mode: LiteralContextMode::Utf8,
        };
    }
    if input.len() >= COMPLEX_CONTEXT_MIN_SIZE && should_use_complex_context(input) {
        return LiteralContextPlan {
            count: 13,
            map: COMPLEX_UTF8_CONTEXT_MAP,
            mode: LiteralContextMode::Utf8,
        };
    }

    const PREFIX_CLASS: [usize; 4] = [0, 0, 1, 2];
    let mut bigrams = [0_usize; 9];
    for start in (0..=input.len() - CONTEXT_SAMPLE_LENGTH).step_by(CONTEXT_SAMPLE_STRIDE) {
        let mut previous = PREFIX_CLASS[usize::from(input[start] >> 6)] * 3;
        for &literal in &input[start + 1..start + CONTEXT_SAMPLE_LENGTH] {
            let current = PREFIX_CLASS[usize::from(literal >> 6)];
            bigrams[previous + current] += 1;
            previous = current * 3;
        }
    }

    let mut monograms = [0_usize; 3];
    let mut two_prefix = [0_usize; 6];
    for (index, &count) in bigrams.iter().enumerate() {
        monograms[index % 3] += count;
        two_prefix[index % 6] += count;
    }
    let total = monograms.iter().sum::<usize>();
    debug_assert!(total != 0);
    let entropy_one = estimate_entropy(&monograms) / total as f64;
    let entropy_two =
        (estimate_entropy(&two_prefix[..3]) + estimate_entropy(&two_prefix[3..])) / total as f64;
    let entropy_three = if quality < 7 {
        entropy_one * 10.0
    } else {
        (estimate_entropy(&bigrams[..3])
            + estimate_entropy(&bigrams[3..6])
            + estimate_entropy(&bigrams[6..]))
            / total as f64
    };

    if entropy_one - entropy_two < CONTEXT_SAVINGS_THRESHOLD
        && entropy_one - entropy_three < CONTEXT_SAVINGS_THRESHOLD
    {
        LiteralContextPlan {
            count: 1,
            map: NO_LITERAL_CONTEXT_MAP,
            mode: LiteralContextMode::Utf8,
        }
    } else if entropy_two - entropy_three < 0.02 {
        LiteralContextPlan {
            count: 2,
            map: SIMPLE_UTF8_CONTEXT_MAP,
            mode: LiteralContextMode::Utf8,
        }
    } else {
        LiteralContextPlan {
            count: 3,
            map: CONTINUATION_CONTEXT_MAP,
            mode: LiteralContextMode::Utf8,
        }
    }
}

fn should_use_complex_context(input: &[u8]) -> bool {
    let mut combined = [0_usize; 32];
    let mut contextual = [[0_usize; 32]; 13];
    let mut total = 0_usize;

    for start in (0..=input.len() - CONTEXT_SAMPLE_LENGTH).step_by(CONTEXT_SAMPLE_STRIDE) {
        let mut second_previous = input[start];
        let mut previous = input[start + 1];
        for &literal in &input[start + 2..start + CONTEXT_SAMPLE_LENGTH] {
            let context_id = LiteralContextMode::Utf8.id(previous, second_previous);
            let context = usize::from(COMPLEX_UTF8_CONTEXT_MAP[usize::from(context_id)]);
            let bucket = usize::from(literal >> 3);
            total += 1;
            combined[bucket] += 1;
            contextual[context][bucket] += 1;
            second_previous = previous;
            previous = literal;
        }
    }

    let entropy_one = estimate_entropy(&combined) / total as f64;
    let entropy_context = contextual
        .iter()
        .map(|histogram| estimate_entropy(histogram))
        .sum::<f64>()
        / total as f64;
    entropy_context <= 3.0 && entropy_one - entropy_context >= CONTEXT_SAVINGS_THRESHOLD
}

fn estimate_entropy(histogram: &[usize]) -> f64 {
    let total = histogram.iter().sum::<usize>();
    if total == 0 {
        return 0.0;
    }
    let total_log = (total as f64).log2();
    histogram
        .iter()
        .filter(|&&count| count != 0)
        .map(|&count| count as f64 * (total_log - (count as f64).log2()))
        .sum()
}

fn collect_literals(
    input: &[u8],
    start: usize,
    end: usize,
    context_plan: &LiteralContextPlan,
    frequencies: &mut [usize],
    splitter: &mut GreedyBlockSplitter,
) {
    if context_plan.count == 1 {
        splitter.add_literal_run(&input[start..end], frequencies);
    } else {
        for position in start..end {
            let literal = input[position];
            frequencies[usize::from(literal)] += 1;
            let context_id = literal_context_id(input, position, context_plan.mode);
            splitter.add_context_symbol(
                usize::from(literal),
                usize::from(context_plan.map[context_id]),
            );
        }
    }
}

impl LiteralContextPlan {
    fn expand(&self, trees: usize) -> Vec<u8> {
        if self.count == 1 {
            return Vec::new();
        }
        (0..trees)
            .step_by(self.count)
            .flat_map(|offset| self.map.map(|id| (offset + usize::from(id)) as u8))
            .collect()
    }
}

fn category_model_bits(
    map: &[u8],
    result: &SplitResult,
    alphabet_size: u16,
    optimize: bool,
    context_bits: Option<usize>,
    extra_header_bits: usize,
) -> Option<usize> {
    let split_encoding = block_split::BlockSplitEncoding::new(result.split.clone())?;
    let codes = prefix_codes(&result.histograms, alphabet_size, optimize)?;
    let mut writer = BitWriter::default();
    split_encoding.write_header(&mut writer);
    if let Some(context_bits) = context_bits {
        if map.is_empty() {
            write_trivial_context_map(&mut writer, codes.len(), context_bits)?;
        } else {
            write_context_map(&mut writer, map, codes.len())?;
        }
    }
    for code in &codes {
        code.write_tree(&mut writer, alphabet_size);
    }
    let symbols = result
        .histograms
        .iter()
        .map(|histogram| histogram.iter().sum::<usize>())
        .sum::<usize>();
    let mut bits = writer.bit_len() + split_encoding.switch_bits(symbols) + extra_header_bits;
    for (code, histogram) in codes.iter().zip(&result.histograms) {
        bits += code.data_bits(histogram);
    }
    Some(bits)
}

fn prefix_codes(
    histograms: &[Vec<usize>],
    alphabet_size: u16,
    optimize: bool,
) -> Option<Vec<PrefixEncoding>> {
    histograms
        .iter()
        .map(|histogram| {
            debug_assert_eq!(histogram.len(), usize::from(alphabet_size));
            let mut histogram = histogram.clone();
            seed_empty_histogram(&mut histogram);
            if optimize {
                super::prefix_code::optimize_huffman_counts_for_rle(&mut histogram);
            }
            PrefixEncoding::from_frequencies(&histogram)
        })
        .collect()
}

pub(super) fn seed_empty_histogram(frequencies: &mut [usize]) {
    if frequencies.iter().all(|&frequency| frequency == 0) {
        frequencies[0] = 1;
    }
}

#[inline(always)]
fn write_literal_slice(writer: &mut BitWriter, code: &PrefixEncoding, literals: &[u8]) {
    code.write_literals(writer, literals);
}

struct LiteralModel<'a> {
    map: &'a [u8],
    mode: LiteralContextMode,
}

fn write_split_literal_range(
    writer: &mut BitWriter,
    cursor: &mut BlockCursor<'_>,
    codes: &[PrefixEncoding],
    input: &[u8],
    start: usize,
    end: usize,
    model: LiteralModel<'_>,
) {
    if model.map.is_empty() {
        cursor.write_plain_literals(writer, codes, &input[start..end]);
    } else {
        for position in start..end {
            let block_type = cursor.before_symbol(writer);
            let tree = usize::from(
                model.map[block_type * 64 + literal_context_id(input, position, model.mode)],
            );
            codes[tree].write_symbol(writer, u16::from(input[position]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{DEFAULT_WINDOW_BITS, EncoderConfig, MAX_META_BLOCK_SIZE, compress_stored};
    use super::{
        COMPLEX_UTF8_CONTEXT_MAP, SIMPLE_UTF8_CONTEXT_MAP, WIDE_FIRST_Q11_MIN_SIZE,
        choose_q5_literal_context, compress_stream, stored_chunk_bits, try_compress,
        uses_wide_q11_passes, window_header_bits,
    };
    use crate::decompress;

    fn default_config() -> EncoderConfig {
        EncoderConfig::new(DEFAULT_WINDOW_BITS, 5, crate::EncoderMode::Generic).unwrap()
    }

    #[test]
    fn regional_context_map_switches_inside_insert_runs() {
        use super::{BitWriter, MatchCommand, build_bundle, write_window_bits};
        let mut input = b"abcd".repeat(1024);
        input.extend(b"wxyz".repeat(1024));
        input.extend(b"abcd".repeat(1024));
        // The copy straddles neither boundary. The first switch is in the
        // initial insert, the second in the trailing insert-only command.
        let command = MatchCommand {
            insert_start: 0,
            insert_length: 6000,
            copy_length: 100,
            copy_length_code: 100,
            distance: 4,
            distance_code: 0,
        };
        let config = default_config();
        let mut bundle = build_bundle(&input, 0, config, &[command], 6100).unwrap();
        (bundle.literal_map, bundle.splits.literal) = bundle.regional_literals(&input).unwrap();
        assert_eq!(bundle.literal_map.len(), 128);
        let mut writer = BitWriter::default();
        write_window_bits(&mut writer, config.window_bits());
        bundle
            .write_split(&mut writer, &input, true, input.len())
            .unwrap();
        let mut decoded = vec![0; input.len() + 1];
        let info = brotli_decompressor::brotli_decode(&writer.finish(), &mut decoded);
        assert!(matches!(
            info.result,
            brotli_decompressor::BrotliResult::ResultSuccess
        ));
        assert_eq!(&decoded[..info.decoded_size], input);
    }

    #[test]
    fn wide_q11_passes_only_for_large_non_utf8_chunks() {
        assert!(!uses_wide_q11_passes(
            WIDE_FIRST_Q11_MIN_SIZE - 1,
            b"\xff\xfe"
        ));
        assert!(!uses_wide_q11_passes(
            WIDE_FIRST_Q11_MIN_SIZE,
            b"mostly valid UTF-8 text with ASCII bytes"
        ));
        assert!(uses_wide_q11_passes(WIDE_FIRST_Q11_MIN_SIZE, b"\xff\xfe"));
    }

    #[test]
    fn literal_only_bundle_round_trips() {
        use super::build_bundle;
        let source: Vec<u8> = (0..2048)
            .map(|i| ((i * 73 + (i / 7) * 19 + (i / 31) * 41) & 0xff) as u8)
            .collect();
        let config =
            EncoderConfig::new(DEFAULT_WINDOW_BITS, 11, crate::EncoderMode::Generic).unwrap();
        let bundle = build_bundle(&source, 0, config, &[], 0).unwrap();
        assert!(bundle.commands.is_empty());
        assert!(bundle.tail_command.is_some());
        let (bundle, _) = bundle.refine(
            &source,
            0,
            super::RecentDistances::default().values(),
            true,
            super::window_header_bits(config.window_bits()),
        );
        let mut writer = super::BitWriter::default();
        super::write_window_bits(&mut writer, config.window_bits());
        bundle.write_best(
            &mut writer,
            &source,
            true,
            source.len(),
            super::window_header_bits(config.window_bits()),
        );
        let encoded = writer.finish();
        let mut decoded = vec![0; source.len() + 1];
        let info = brotli_decompressor::brotli_decode(&encoded, &mut decoded);
        assert!(matches!(
            info.result,
            brotli_decompressor::BrotliResult::ResultSuccess
        ));
        assert_eq!(&decoded[..info.decoded_size], source.as_slice());
    }

    #[test]
    fn distance_context_follows_wire_copy_length() {
        let parsed = super::MatchCommand {
            insert_start: 0,
            insert_length: 0,
            copy_length: 10,
            copy_length_code: 2,
            distance: 4,
            distance_code: 0,
        };
        let encoded = super::encode_match(&parsed, 0, 0);
        assert_eq!(encoded.distance_context, 0);
    }

    #[test]
    fn high_quality_distance_context_models_round_trip() {
        use super::super::match_finder::create_backward_references;
        use super::build_bundle;
        let source = include_bytes!("../../benches/fixtures/real/ShareTechMono-Regular.ttf");
        let config =
            EncoderConfig::new(DEFAULT_WINDOW_BITS, 10, crate::EncoderMode::Generic).unwrap();
        let parse = create_backward_references(
            source,
            config.quality(),
            config.max_backward_distance(),
            config.max_distance(),
            config.search_depth(),
            config.max_lazy_delays(),
        );
        let mut bundle =
            build_bundle(source, 0, config, &parse.commands, parse.tail_start).unwrap();
        let variants = bundle.high_quality_split_variants(source);
        assert!(
            variants
                .iter()
                .any(|(_, distance_map, _)| !distance_map.is_empty())
        );
        for (literal_map, distance_map, splits) in variants {
            bundle.literal_map = literal_map;
            bundle.distance_map = distance_map;
            bundle.splits = splits;
            for prefix in 0..8 {
                let mut writer = super::BitWriter::default();
                bundle.write_best(&mut writer, source, true, source.len(), prefix);
                assert_eq!(
                    bundle.best_body_bits(true, source.len(), prefix),
                    writer.bit_len()
                );
            }
        }
        let encoded = try_compress(source, config).unwrap();
        let mut decoded = vec![0; source.len() + 1];
        let info = brotli_decompressor::brotli_decode(&encoded, &mut decoded);
        assert!(matches!(
            info.result,
            brotli_decompressor::BrotliResult::ResultSuccess
        ));
        assert_eq!(&decoded[..info.decoded_size], source.as_slice());
    }

    #[test]
    fn refined_metablocks_share_only_the_selected_distance_cache() {
        use super::{BitWriter, MatchFinder, emit_chunk, write_window_bits};
        let mut source = Vec::new();
        for i in 0..400 {
            source.extend_from_slice(
                format!(
                    "record {}: accounting for information and development in region {}.\n",
                    i % 71,
                    i % 13
                )
                .as_bytes(),
            );
        }
        let config = EncoderConfig::new(10, 11, crate::EncoderMode::Font).unwrap();
        let mut finder = MatchFinder::new(
            config.quality(),
            config.max_backward_distance(),
            config.max_distance(),
            config.search_depth(),
            config.max_lazy_delays(),
        );
        let mut writer = BitWriter::default();
        write_window_bits(&mut writer, config.window_bits());
        let mut start = 0;
        for end in [4021, 9735, 16212, source.len()] {
            start = emit_chunk(
                &source[..end],
                start,
                &mut finder,
                &mut writer,
                config,
                end == source.len(),
            );
            assert_eq!(start, end);
        }
        let encoded = writer.finish();
        let mut decoded = vec![0; source.len() + 1];
        let info = brotli_decompressor::brotli_decode(&encoded, &mut decoded);
        assert!(matches!(
            info.result,
            brotli_decompressor::BrotliResult::ResultSuccess
        ));
        assert_eq!(&decoded[..info.decoded_size], source);
    }

    #[test]
    fn greedy_stream_round_trips_text() {
        let source = b"the quick brown fox jumps over the lazy dog; the quick brown fox jumps over the lazy dog.";
        let encoded = try_compress(source, default_config()).unwrap();
        assert_eq!(decompress(&encoded, source.len()).unwrap(), source);
    }

    #[test]
    fn greedy_stream_round_trips_mixed_distances() {
        let source =
            b"alpha beta gamma alpha beta delta alpha beta gamma alpha beta delta".repeat(64);
        let encoded = try_compress(&source, default_config()).unwrap();
        assert_eq!(decompress(&encoded, source.len()).unwrap(), source);
    }

    #[test]
    fn implicit_last_distance_round_trips() {
        let source = b"abcdabcdabcd";
        let encoded = try_compress(source, default_config()).unwrap();
        assert_eq!(decompress(&encoded, source.len()).unwrap(), source);
    }

    #[test]
    fn q5_block_split_stream_round_trips() {
        let mut source = b"alpha beta gamma delta epsilon zeta eta theta ".repeat(256);
        source.extend(b"function(x){return x*x+17;} const value = 123456789; ".repeat(256));
        let encoded = try_compress(&source, default_config()).unwrap();
        assert_eq!(decompress(&encoded, source.len()).unwrap(), source);
    }

    #[test]
    fn q5_context_maps_match_reference_shapes() {
        assert_eq!(&SIMPLE_UTF8_CONTEXT_MAP[..4], &[0, 0, 1, 1]);
        assert_eq!(
            SIMPLE_UTF8_CONTEXT_MAP
                .iter()
                .filter(|&&value| value == 1)
                .count(),
            2
        );
        assert_eq!(COMPLEX_UTF8_CONTEXT_MAP.iter().copied().max(), Some(12));
    }

    #[test]
    fn short_input_skips_literal_context_modeling() {
        assert_eq!(choose_q5_literal_context(&[b'a'; 63], 5).count, 1);
    }

    #[test]
    fn reference_decoder_accepts_greedy_output() {
        let source = b"general greedy LZ77 should interoperate with the Brotli reference decoder. "
            .repeat(128);
        let encoded = try_compress(&source, default_config()).unwrap();
        let mut decoded = vec![0_u8; source.len() + 1];
        let info = brotli_decompressor::brotli_decode(&encoded, &mut decoded);

        assert!(matches!(
            info.result,
            brotli_decompressor::BrotliResult::ResultSuccess
        ));
        assert_eq!(info.decoded_size, source.len());
        assert_eq!(&decoded[..info.decoded_size], source);
    }

    #[test]
    fn window_header_bit_counts_match_serialized_headers() {
        for window_bits in 10..=24 {
            let mut writer = super::super::bit_writer::BitWriter::default();
            super::write_window_bits(&mut writer, window_bits);
            assert_eq!(writer.bit_len(), window_header_bits(window_bits));
        }
    }

    #[test]
    fn stored_chunk_cost_matches_serialized_metablock() {
        for length in [
            1,
            2,
            0x1_0000,
            0x1_0001,
            0x10_0000,
            0x10_0001,
            MAX_META_BLOCK_SIZE,
        ] {
            let mut writer = super::super::bit_writer::BitWriter::default();
            super::super::write_uncompressed_metablock(&mut writer, &vec![0_u8; length]);
            assert_eq!(writer.bit_len(), stored_chunk_bits(length));
        }
    }

    #[test]
    fn multi_metablock_stream_round_trips() {
        let unit = b"the quick brown fox jumps over the lazy dog. ".repeat(96);
        let mut source = unit.repeat(MAX_META_BLOCK_SIZE / unit.len() + 2);
        source.truncate(MAX_META_BLOCK_SIZE + 4096);

        let encoded = compress_stream(&source, default_config());
        assert!(encoded.len() < source.len() / 10);
        assert_eq!(decompress(&encoded, source.len()).unwrap(), source);

        let mut decoded = vec![0_u8; source.len() + 1];
        let info = brotli_decompressor::brotli_decode(&encoded, &mut decoded);
        assert!(matches!(
            info.result,
            brotli_decompressor::BrotliResult::ResultSuccess
        ));
        assert_eq!(info.decoded_size, source.len());
        assert_eq!(&decoded[..info.decoded_size], source);
    }

    #[test]
    fn multi_metablock_stream_falls_back_to_stored_chunks() {
        // Pseudo-random bytes defeat literal coding (compressed exceeds stored
        // once tree overhead is counted), so every metablock is emitted stored
        // and the distance-cache snapshots are restored per chunk.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut source = vec![0_u8; MAX_META_BLOCK_SIZE + 64];
        for chunk in source.as_chunks_mut::<8>().0 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            chunk.copy_from_slice(&state.to_le_bytes());
        }

        let encoded = compress_stream(&source, default_config());
        assert_eq!(encoded, compress_stored(&source, default_config()));
        assert_eq!(decompress(&encoded, source.len()).unwrap(), source);

        let mut decoded = vec![0_u8; source.len() + 1];
        let info = brotli_decompressor::brotli_decode(&encoded, &mut decoded);
        assert!(matches!(
            info.result,
            brotli_decompressor::BrotliResult::ResultSuccess
        ));
        assert_eq!(info.decoded_size, source.len());
        assert_eq!(&decoded[..info.decoded_size], source);
    }
}
