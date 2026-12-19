use super::bit_reader::{BULK_INPUT, BitReader, BulkReader, MAX_BULK_LITERALS};
use super::block_state::BlockState;
use super::command::{Command, CommandDecoder, distance_context};
use super::compressed_header::CompressedHeader;
use super::compressed_trees::CompressedTrees;
use super::context::LiteralContextMode;
use super::distance::{DistanceError, RecentDistances};
use super::history::{HistoryError, Output};
use super::prefix_code::PrefixCode;
use crate::dictionary::{self, DictionaryError};

// Bulk decoding reserves enough input for every possible 15-bit literal code.
// Refill the 64-bit reservoir without repeating bounds checks on the hot path.
macro_rules! refill_bulk_word {
    ($word:ident, $available:ident, $tail:ident) => {
        if $available < 15 {
            // SAFETY: callers of the bulk literal loops keep at least eight
            // bytes in `tail` before every refill (see BulkReader budgets).
            let next = u64::from_le(unsafe { $tail.as_ptr().cast::<u64>().read_unaligned() });
            let advance = (63 - $available) / 8;
            // SAFETY: `advance <= 7` and the invariant above keeps the slice
            // nonempty past that offset.
            $tail = unsafe { $tail.get_unchecked(advance as usize..) };
            $word |= next << $available;
            $available += advance * 8;
        }
    };
}

// Decode four bytes per loop iteration to amortize loop control in the
// literal-heavy paths while keeping each code step sequential.
macro_rules! decode_chunks4 {
    ($output:expr, $byte:ident, $body:block) => {{
        let (chunks, remainder) = $output.as_chunks_mut::<4>();
        for chunk in chunks {
            {
                let $byte = &mut chunk[0];
                $body
            }
            {
                let $byte = &mut chunk[1];
                $body
            }
            {
                let $byte = &mut chunk[2];
                $body
            }
            {
                let $byte = &mut chunk[3];
                $body
            }
        }
        for $byte in remainder {
            $body
        }
    }};
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompressedStatus {
    NeedInput,
    NeedOutput,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CompressedProgress {
    pub(super) produced: usize,
    pub(super) status: CompressedStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompressedBlockError {
    MetaBlockOverflow,
    Distance(DistanceError),
    History(HistoryError),
    Dictionary(DictionaryError),
}

impl From<DistanceError> for CompressedBlockError {
    fn from(error: DistanceError) -> Self {
        Self::Distance(error)
    }
}

impl From<HistoryError> for CompressedBlockError {
    fn from(error: HistoryError) -> Self {
        Self::History(error)
    }
}

impl From<DictionaryError> for CompressedBlockError {
    fn from(error: DictionaryError) -> Self {
        Self::Dictionary(error)
    }
}

#[derive(Debug)]
pub(super) struct CompressedBlock {
    trees: CompressedTrees,
    header: CompressedHeader,
    state: CommandState,
    literal_blocks: BlockState,
    command_blocks: BlockState,
    distance_blocks: BlockState,
}

#[derive(Debug)]
struct CommandState {
    dictionary_output: [u8; dictionary::MAX_TRANSFORMED_LENGTH],
    remaining: usize,
    phase: Phase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Command(Option<CommandDecoder>),
    Literals(Command),
    Distance {
        copy_length: usize,
        symbol: Option<u16>,
    },
    Copy {
        remaining: usize,
        distance: usize,
    },
    Dictionary {
        offset: usize,
        end: usize,
    },
    Done,
}

impl CompressedBlock {
    pub(super) fn new(header: CompressedHeader, mut trees: CompressedTrees, length: usize) -> Self {
        // Trees can be shared across block types with different modes.
        // Tag for the first mode only; other modes use the raw low byte.
        if trees.literal.len() > 1 {
            let mode = LiteralContextMode::from_bits(header.literal_context_modes[0]);
            for tree in &mut trees.literal {
                tree.materialize_single();
                tree.tag_literals(mode);
            }
        }
        Self {
            trees,

            literal_blocks: BlockState::new(&header.literal_partition),
            command_blocks: BlockState::new(&header.command_partition),
            distance_blocks: BlockState::new(&header.distance_partition),
            header,
            state: CommandState {
                dictionary_output: [0; dictionary::MAX_TRANSFORMED_LENGTH],
                remaining: length,
                phase: Phase::Command(None),
            },
        }
    }

    #[cfg(test)]
    fn process(
        &mut self,
        reader: &mut BitReader,
        input: &[u8],
        input_cursor: &mut usize,
        output: &mut [u8],
        history: &mut super::history::History,
        recent_distances: &mut RecentDistances,
    ) -> Result<CompressedProgress, CompressedBlockError> {
        let result = self.run(
            reader,
            input,
            input_cursor,
            Output {
                bytes: output,
                start: 0,
                history,
            },
            recent_distances,
        )?;
        history.push_slice(&output[..result.produced]);
        Ok(result)
    }

    pub(super) fn run(
        &mut self,
        reader: &mut BitReader,
        input: &[u8],
        input_cursor: &mut usize,
        Output {
            bytes: output,
            start,
            history,
        }: Output<'_>,
        recent_distances: &mut RecentDistances,
    ) -> Result<CompressedProgress, CompressedBlockError> {
        let mut output_cursor = start;
        let input_start = *input_cursor;
        // Fall through the stages of a complete command. On suspension the
        // saved phase skips stages whose symbols have already been consumed.
        let status = 'commands: loop {
            if self.state.phase == Phase::Command(None)
                && input.len() - *input_cursor >= BULK_INPUT
                && output.len() - output_cursor > MAX_BULK_LITERALS
            {
                output_cursor = self.run_bulk(
                    reader,
                    input,
                    input_cursor,
                    Output {
                        bytes: output,
                        start: output_cursor,
                        history,
                    },
                    recent_distances,
                )?;
            }
            let Self {
                header,
                trees: codes,
                state,
                ..
            } = self;
            if let Phase::Command(pending) = state.phase {
                let decoder = if let Some(decoder) = pending {
                    decoder
                } else {
                    if state.remaining == 0 {
                        state.phase = Phase::Done;
                        break 'commands CompressedStatus::Done;
                    }

                    let Some(block_type) = self.command_blocks.current(
                        &header.command_partition,
                        reader,
                        input,
                        input_cursor,
                    ) else {
                        break 'commands CompressedStatus::NeedInput;
                    };
                    let command_tree = &codes.command[usize::from(block_type)];
                    let Some(symbol) = command_tree.decode(reader, input, input_cursor) else {
                        break 'commands CompressedStatus::NeedInput;
                    };
                    self.command_blocks.consume(1);
                    CommandDecoder::new(symbol)
                };
                let Some(command) = decoder.decode(reader, input, input_cursor) else {
                    state.phase = Phase::Command(Some(decoder));
                    break 'commands CompressedStatus::NeedInput;
                };
                state.phase = Phase::Literals(command);
            }

            if let Phase::Literals(mut command) = state.phase {
                if command.insert_length > state.remaining {
                    return Err(CompressedBlockError::MetaBlockOverflow);
                }
                while command.insert_length != 0 {
                    if output_cursor == output.len() {
                        break 'commands CompressedStatus::NeedOutput;
                    }
                    let Some(block_type) = self.literal_blocks.current(
                        &header.literal_partition,
                        reader,
                        input,
                        input_cursor,
                    ) else {
                        break 'commands CompressedStatus::NeedInput;
                    };
                    let mut count = command
                        .insert_length
                        .min(output.len() - output_cursor)
                        .min(self.literal_blocks.remaining());
                    let literals = LiteralBlock::new(header, codes, usize::from(block_type));
                    let previous = history.context(&output[..output_cursor]);
                    let capacity = BulkReader::literal_capacity(input.len() - *input_cursor);
                    let produced = if count.min(capacity) >= 8 {
                        let mut bits = BulkReader::new(reader, &input[*input_cursor..]);
                        count = count.min(capacity);
                        let dst = &mut output[output_cursor..output_cursor + count];
                        let n = if count >= 256 && literals.trees.len() > 1 {
                            bits = literals.decode_long(dst, previous, bits);
                            count
                        } else {
                            literals.decode(dst, previous, |tree| Some(bits.symbol(tree)))
                        };
                        *input_cursor = input.len() - bits.finish(reader);
                        n
                    } else {
                        literals.decode(
                            &mut output[output_cursor..output_cursor + count],
                            previous,
                            |tree| tree.decode(reader, input, input_cursor),
                        )
                    };
                    output_cursor += produced;
                    self.literal_blocks.consume(produced);
                    state.remaining -= produced;

                    command.insert_length -= produced;
                    if command.insert_length != 0 {
                        state.phase = Phase::Literals(command);
                    }
                    if produced < count {
                        break 'commands CompressedStatus::NeedInput;
                    }
                }
                if state.remaining == 0 {
                    state.phase = Phase::Done;
                    break 'commands CompressedStatus::Done;
                }
                let copy_length = command.copy_length;
                if command.implicit_distance_zero {
                    state.begin_copy(
                        copy_length,
                        recent_distances.last(),
                        history.distance_limit(output_cursor),
                    )?;
                } else {
                    state.phase = Phase::Distance {
                        copy_length,
                        symbol: None,
                    };
                }
            }

            if let Phase::Distance {
                copy_length,
                symbol,
            } = state.phase
            {
                let symbol = if let Some(symbol) = symbol {
                    symbol
                } else {
                    let Some(block_type) = self.distance_blocks.current(
                        &header.distance_partition,
                        reader,
                        input,
                        input_cursor,
                    ) else {
                        break 'commands CompressedStatus::NeedInput;
                    };
                    let index =
                        usize::from(block_type) * 4 + usize::from(distance_context(copy_length));
                    let tree = &codes.distance[usize::from(header.distance_context_map[index])];
                    let Some(symbol) = tree.decode(reader, input, input_cursor) else {
                        break 'commands CompressedStatus::NeedInput;
                    };
                    self.distance_blocks.consume(1);
                    symbol
                };
                let Some(distance) = recent_distances.decode(
                    symbol,
                    header.distance_postfix_bits,
                    header.num_direct_distance_codes,
                    reader,
                    input,
                    input_cursor,
                )?
                else {
                    state.phase = Phase::Distance {
                        copy_length,
                        symbol: Some(symbol),
                    };
                    break 'commands CompressedStatus::NeedInput;
                };

                let is_lz77 = state.begin_copy(
                    copy_length,
                    distance,
                    history.distance_limit(output_cursor),
                )?;
                if symbol != 0 && is_lz77 {
                    recent_distances.push(distance);
                }
            }

            match state.phase {
                Phase::Copy {
                    remaining,
                    distance,
                } => {
                    if output_cursor == output.len() {
                        break 'commands CompressedStatus::NeedOutput;
                    }
                    let produced = history.copy_at(output, output_cursor, distance, remaining)?;
                    output_cursor += produced;
                    state.remaining -= produced;
                    if produced != remaining {
                        state.phase = Phase::Copy {
                            remaining: remaining - produced,
                            distance,
                        };
                        break 'commands CompressedStatus::NeedOutput;
                    }
                    state.phase = Phase::Command(None);
                }
                Phase::Dictionary { offset, end } => {
                    if output_cursor == output.len() {
                        break 'commands CompressedStatus::NeedOutput;
                    }
                    let produced = state.emit_dictionary(&mut output[output_cursor..], offset, end);
                    state.remaining -= produced;
                    output_cursor += produced;
                }
                Phase::Done => break 'commands CompressedStatus::Done,
                _ => unreachable!("command, literal and distance stages resolved above"),
            }
        };
        // On NeedInput all staged bits belong to an incomplete field.
        // Otherwise return whole unused bytes, including the next frame.
        if status != CompressedStatus::NeedInput {
            reader.return_lookahead(input_start, input_cursor);
        }
        Ok(CompressedProgress {
            produced: output_cursor - start,
            status,
        })
    }

    // Work between block switches with a local reservoir. A command that
    // crosses a boundary hands off at the first unfinished stage; no symbol
    // is replayed. The caller handles switches and short tails.
    #[inline(never)]
    fn run_bulk(
        &mut self,
        reader: &mut BitReader,
        input: &[u8],
        input_cursor: &mut usize,
        Output {
            bytes: output,
            start,
            history,
        }: Output<'_>,
        recent_distances: &mut RecentDistances,
    ) -> Result<usize, CompressedBlockError> {
        let Self {
            header,
            trees: codes,
            state,
            ..
        } = self;
        let mut bits = BulkReader::new(reader, &input[*input_cursor..]);
        let command_tree = super::prefix_code::BulkTree::from_code(
            &codes.command[self.command_blocks.block_type()],
        );
        let base = self.distance_blocks.block_type() * 4;
        let distance_trees: [_; 4] = std::array::from_fn(|i| {
            super::prefix_code::BulkTree::from_code(
                &codes.distance[usize::from(header.distance_context_map[base + i])],
            )
        });
        let literals = LiteralBlock::new(header, codes, self.literal_blocks.block_type());
        let single_tree = literals.resolve_single();
        let full_tables = if matches!(single_tree, SingleTree::None) {
            literals.full_tables()
        } else {
            None
        };
        let mut pos = start;
        // A metablock spans at most 2^24 bytes beyond a valid slice offset.
        let end = pos + state.remaining;
        let stop = end.min(output.len());
        while bits.has_command()
            && stop - pos > MAX_BULK_LITERALS
            && self.command_blocks.remaining() != 0
            && self.distance_blocks.remaining() != 0
        {
            let cmd = CommandDecoder::new(bits.symbol_tree(command_tree)).decode_bulk(&mut bits);
            self.command_blocks.consume(1);
            if cmd.insert_length > MAX_BULK_LITERALS
                || cmd.insert_length > self.literal_blocks.remaining()
            {
                state.phase = Phase::Literals(cmd);
                break;
            }
            if cmd.insert_length != 0 {
                let previous = history.context(&output[..pos]);
                let dst = &mut output[pos..pos + cmd.insert_length];
                match single_tree {
                    SingleTree::None => {
                        if let Some(tables) = &full_tables {
                            bits = literals.decode_full(dst, previous, bits, tables);
                        } else {
                            literals.decode(dst, previous, |tree| Some(bits.symbol(tree)));
                        }
                    }
                    tree => bits = literals.decode_single(dst, bits, tree),
                }
                self.literal_blocks.consume(cmd.insert_length);
                pos += cmd.insert_length;
            }
            let len = cmd.copy_length;
            let (distance, update) = if cmd.implicit_distance_zero {
                (recent_distances.last(), false)
            } else {
                let sym = bits.symbol_tree(distance_trees[usize::from(distance_context(len))]);
                self.distance_blocks.consume(1);
                let distance = recent_distances.decode_bulk(
                    sym,
                    header.distance_postfix_bits,
                    header.num_direct_distance_codes,
                    &mut bits,
                )?;
                (distance, sym != 0)
            };
            let limit = history.distance_limit(pos);
            if let Some(word_end) = state.prepare_copy(len, distance, limit, end - pos)? {
                pos += state.emit_dictionary(&mut output[pos..], 0, word_end);
                if state.phase != Phase::Command(None) {
                    break;
                }
                continue;
            }
            if update {
                recent_distances.push(distance);
            }
            let produced = history.copy_at(output, pos, distance, len)?;
            pos += produced;
            if produced < len {
                state.phase = Phase::Copy {
                    remaining: len - produced,
                    distance,
                };
                break;
            }
        }

        *input_cursor = input.len() - bits.finish(reader);
        state.remaining = end - pos;
        Ok(pos)
    }
}

#[derive(Clone, Copy)]
enum SingleTree<'a> {
    None,
    Full(&'a super::prefix_code::Entry),
    Table(super::prefix_code::TableRef<'a>),
    Symbol(u8),
}

struct LiteralBlock<'a> {
    mode: LiteralContextMode,
    tagged: bool,
    map: &'a [u8],
    trees: &'a [PrefixCode],
}

impl<'a> LiteralBlock<'a> {
    fn new(header: &'a CompressedHeader, codes: &'a CompressedTrees, block: usize) -> Self {
        Self {
            mode: LiteralContextMode::from_bits(header.literal_context_modes[block]),
            tagged: header.literal_context_modes[block] == header.literal_context_modes[0],
            map: &header.literal_context_map[block * 64..][..64],
            trees: &codes.literal,
        }
    }

    #[inline(always)]
    fn single_tree(&self) -> Option<&'a PrefixCode> {
        if let [tree] = self.trees {
            return Some(tree);
        }
        let first = *self.map.first()?;
        if self.map.iter().all(|&index| index == first) {
            self.trees.get(usize::from(first))
        } else {
            None
        }
    }

    #[inline(always)]
    fn decode_single<'b>(
        &self,
        output: &mut [u8],
        bits: BulkReader<'b>,
        tree: SingleTree<'a>,
    ) -> BulkReader<'b> {
        match tree {
            SingleTree::None => unreachable!("single-tree decoder requires a tree"),
            SingleTree::Symbol(symbol) => {
                output.fill(symbol);
                bits
            }
            SingleTree::Full(table) => self.decode_single_table(output, bits, table),
            SingleTree::Table(table) => self.decode_single_ref(output, bits, table),
        }
    }

    #[inline(always)]
    fn decode_single_ref<'b>(
        &self,
        output: &mut [u8],
        bits: BulkReader<'b>,
        table: super::prefix_code::TableRef<'a>,
    ) -> BulkReader<'b> {
        let (mut word, mut available, mut tail) = bits.into_parts();
        for byte in output {
            if available < 15 {
                let next = u64::from_le_bytes(*tail.first_chunk().unwrap());
                let advance = (63 - available) / 8;
                tail = &tail[advance as usize..];
                word |= next << available;
                available += advance * 8;
            }
            let (literal, n, _) = table.lookup_tagged(word as usize);
            word >>= n;
            available -= u32::from(n);
            *byte = literal as u8;
        }
        BulkReader::from_parts(word, available, tail)
    }

    #[inline(always)]
    fn resolve_single(&self) -> SingleTree<'a> {
        let Some(tree) = self.single_tree() else {
            return SingleTree::None;
        };
        if let Some(symbol) = tree.single_symbol() {
            SingleTree::Symbol(symbol)
        } else if let Some(entry) = tree.full_entry() {
            SingleTree::Full(entry)
        } else if let Some(table) = tree.table_ref() {
            SingleTree::Table(table)
        } else {
            SingleTree::None
        }
    }

    #[inline(always)]
    fn full_tables(&self) -> Option<[&'a super::prefix_code::Entry; 64]> {
        let first = self.trees.first()?.full_entry()?;
        let mut tables = [first; 64];
        for (table, &index) in tables.iter_mut().zip(self.map) {
            *table = self.trees[usize::from(index)].full_entry()?;
        }
        Some(tables)
    }

    #[inline(always)]
    fn decode_single_table<'b>(
        &self,
        output: &mut [u8],
        bits: BulkReader<'b>,
        table: &super::prefix_code::Entry,
    ) -> BulkReader<'b> {
        use super::prefix_code::lookup_full;
        let (mut word, mut available, mut tail) = bits.into_parts();
        macro_rules! decode_one {
            ($byte:expr) => {{
                refill_bulk_word!(word, available, tail);
                let (literal, n, _) = lookup_full(table, word as usize);
                word >>= n;
                available -= u32::from(n);
                *$byte = literal as u8;
            }};
        }
        let (chunks, remainder) = output.as_chunks_mut::<4>();
        for chunk in chunks {
            decode_one!(&mut chunk[0]);
            decode_one!(&mut chunk[1]);
            decode_one!(&mut chunk[2]);
            decode_one!(&mut chunk[3]);
        }
        for byte in remainder {
            decode_one!(byte);
        }
        BulkReader::from_parts(word, available, tail)
    }

    #[inline(always)]
    fn decode_full<'b>(
        &self,
        output: &mut [u8],
        (prev, prev2): (u8, u8),
        bits: BulkReader<'b>,
        tables: &[&super::prefix_code::Entry; 64],
    ) -> BulkReader<'b> {
        use super::prefix_code::lookup_full;
        let (mut word, mut available, mut tail) = bits.into_parts();
        let mut context = usize::from(self.mode.id(prev, prev2));
        if self.tagged {
            let mut second = self.mode.second_bits(prev);
            decode_chunks4!(output, byte, {
                refill_bulk_word!(word, available, tail);
                debug_assert!(context < 64);
                // SAFETY: context ids are six-bit values by construction.
                let table = unsafe { tables.get_unchecked(context) };
                let (literal, n, next_second) = lookup_full(table, word as usize);
                word >>= n;
                available -= u32::from(n);
                *byte = literal as u8;
                context = usize::from((literal >> 8) as u8 | second);
                second = next_second;
            });
        } else {
            let mut prev = prev;
            decode_chunks4!(output, byte, {
                refill_bulk_word!(word, available, tail);
                debug_assert!(context < 64);
                // SAFETY: context ids are six-bit values by construction.
                let table = unsafe { tables.get_unchecked(context) };
                let (literal, n, _) = lookup_full(table, word as usize);
                word >>= n;
                available -= u32::from(n);
                *byte = literal as u8;
                context = usize::from(self.mode.id(*byte, prev));
                prev = *byte;
            });
        }
        BulkReader::from_parts(word, available, tail)
    }

    // Only long runs amortize resolving all 64 contexts. Keep this scratch
    // table off the ordinary command path and local to the current block.
    #[inline(never)]
    fn decode_long<'b>(
        &self,
        output: &mut [u8],
        (mut prev, prev2): (u8, u8),
        bits: BulkReader<'b>,
    ) -> BulkReader<'b> {
        use super::prefix_code::TableRef;
        match self.resolve_single() {
            SingleTree::None => {}
            tree => return self.decode_single(output, bits, tree),
        }
        if let Some(full_tables) = self.full_tables() {
            return self.decode_full(output, (prev, prev2), bits, &full_tables);
        }
        let (mut word, mut available, mut tail) = bits.into_parts();
        let mut tables = [TableRef::empty(); 64];
        let mut all_tables = true;
        for (table, &index) in tables.iter_mut().zip(self.map) {
            match self.trees[usize::from(index)].table_ref() {
                Some(resolved) => *table = resolved,
                None => {
                    all_tables = false;
                    break;
                }
            }
        }
        if !all_tables {
            let mut trees = [&self.trees[0]; 64];
            for (tree, &index) in trees.iter_mut().zip(self.map) {
                *tree = &self.trees[usize::from(index)];
            }
            let mut context = self.mode.id(prev, prev2);
            decode_chunks4!(output, byte, {
                refill_bulk_word!(word, available, tail);
                let second = if self.tagged {
                    self.mode.second_bits(prev)
                } else {
                    0
                };
                let (literal, n) = trees[usize::from(context)].lookup(word as usize);
                word >>= n;
                available -= u32::from(n);
                *byte = literal as u8;
                context = if self.tagged {
                    (literal >> 8) as u8 | second
                } else {
                    self.mode.id(*byte, prev)
                };
                prev = *byte;
            });
            return BulkReader::from_parts(word, available, tail);
        }
        let mut context = usize::from(self.mode.id(prev, prev2));
        if self.tagged {
            let mut second = self.mode.second_bits(prev);
            decode_chunks4!(output, byte, {
                refill_bulk_word!(word, available, tail);
                let (literal, n, next_second) = tables[context & 63].lookup_tagged(word as usize);
                word >>= n;
                available -= u32::from(n);
                *byte = literal as u8;
                context = usize::from((literal >> 8) as u8 | second);
                second = next_second;
            });
        } else {
            decode_chunks4!(output, byte, {
                refill_bulk_word!(word, available, tail);
                let (literal, n, _) = tables[context & 63].lookup_tagged(word as usize);
                word >>= n;
                available -= u32::from(n);
                *byte = literal as u8;
                context = usize::from(self.mode.id(*byte, prev));
                prev = *byte;
            });
        }
        BulkReader::from_parts(word, available, tail)
    }

    #[inline(always)]
    fn decode(
        &self,
        output: &mut [u8],
        previous: (u8, u8),
        mut read: impl FnMut(&PrefixCode) -> Option<u16>,
    ) -> usize {
        if let Some(tree) = self.single_tree() {
            for (index, byte) in output.iter_mut().enumerate() {
                let Some(literal) = read(tree) else {
                    return index;
                };
                *byte = literal as u8;
            }
            return output.len();
        }
        self.decode_contexts(output, previous, |id| {
            read(&self.trees[usize::from(self.map[id])])
        })
    }

    #[inline(always)]
    fn decode_contexts(
        &self,
        output: &mut [u8],
        (mut prev, prev2): (u8, u8),
        mut read: impl FnMut(usize) -> Option<u16>,
    ) -> usize {
        let mut context = self.mode.id(prev, prev2);
        for (index, byte) in output.iter_mut().enumerate() {
            let Some(literal) = read(usize::from(context)) else {
                return index;
            };
            *byte = literal as u8;
            context = if self.tagged {
                (literal >> 8) as u8 | self.mode.second_bits(prev)
            } else {
                self.mode.id(*byte, prev)
            };
            prev = *byte;
        }
        output.len()
    }
}

impl CommandState {
    // Keep ordinary match setup in the command loop alongside the short copy.
    #[inline(always)]
    fn begin_copy(
        &mut self,
        copy_length: usize,
        distance: usize,
        max_backward_distance: usize,
    ) -> Result<bool, CompressedBlockError> {
        if let Some(end) =
            self.prepare_copy(copy_length, distance, max_backward_distance, self.remaining)?
        {
            self.phase = Phase::Dictionary { offset: 0, end };
            return Ok(false);
        }
        self.phase = Phase::Copy {
            remaining: copy_length,
            distance,
        };
        Ok(true)
    }

    // A dictionary transform replaces the requested length and never
    // enters the distance ring. None denotes an ordinary history match.
    #[inline(always)]
    fn prepare_copy(
        &mut self,
        copy_length: usize,
        distance: usize,
        max_backward_distance: usize,
        remaining: usize,
    ) -> Result<Option<usize>, CompressedBlockError> {
        if distance <= max_backward_distance {
            if copy_length > remaining {
                return Err(CompressedBlockError::MetaBlockOverflow);
            }
            return Ok(None);
        }
        let end = dictionary::transform_into(
            distance,
            copy_length,
            max_backward_distance,
            &mut self.dictionary_output,
        )?;
        if end > remaining {
            return Err(CompressedBlockError::MetaBlockOverflow);
        }
        Ok(Some(end))
    }

    #[inline(never)]
    fn emit_dictionary(&mut self, output: &mut [u8], offset: usize, end: usize) -> usize {
        let produced = (end - offset).min(output.len());
        let next = offset + produced;
        dictionary::copy_short(
            &mut output[..produced],
            &self.dictionary_output[offset..next],
        );
        self.phase = if next == end {
            Phase::Command(None)
        } else {
            Phase::Dictionary { offset: next, end }
        };
        produced
    }
}

#[cfg(test)]
mod tests {
    use super::{CompressedBlock, CompressedBlockError, CompressedStatus};
    use crate::decode::bit_reader::BitReader;
    use crate::decode::block_partition::BlockPartition;
    use crate::decode::compressed_header::CompressedHeader;
    use crate::decode::compressed_trees::CompressedTrees;
    use crate::decode::distance::RecentDistances;
    use crate::decode::history::History;
    use crate::decode::prefix_code::PrefixCode;

    fn partition() -> BlockPartition {
        BlockPartition {
            num_types: 1,
            type_code: None,
            length_code: None,
            first_length: None,
        }
    }

    fn header(direct_distance_codes: u16) -> CompressedHeader {
        CompressedHeader {
            literal_partition: partition(),
            command_partition: partition(),
            distance_partition: partition(),
            distance_postfix_bits: 0,
            num_direct_distance_codes: direct_distance_codes,
            literal_context_modes: vec![0],
            num_literal_trees: 1,
            literal_context_map: vec![0; 64],
            num_distance_trees: 1,
            distance_context_map: vec![0; 4],
        }
    }

    fn trees(literal: u16, command: u16, distance: u16) -> CompressedTrees {
        CompressedTrees {
            literal: vec![PrefixCode::single(literal)],
            command: vec![PrefixCode::single(command)],
            distance: vec![PrefixCode::single(distance)],
        }
    }

    #[test]
    fn resolved_literal_contexts_match_incremental_decoding() {
        let input: [u8; 2056] = std::array::from_fn(|i| (i * 137 + i / 7) as u8);
        let trees = [
            PrefixCode::from_code_lengths(&[8; 256]).unwrap(),
            PrefixCode::from_code_lengths(&[7; 128]).unwrap(),
            PrefixCode::single(243),
        ];
        let map: [u8; 64] = std::array::from_fn(|i| ((i ^ (i >> 3)) % trees.len()) as u8);
        for mode in 0..4 {
            let block = super::LiteralBlock {
                mode: super::LiteralContextMode::from_bits(mode),
                tagged: false,
                map: &map,
                trees: &trees,
            };
            let previous = (197, 62);
            let mut expected = [0; 1024];
            let mut reader = BitReader::default();
            let mut cursor = 0;
            assert_eq!(
                block.decode(&mut expected, previous, |tree| {
                    tree.decode(&mut reader, &input, &mut cursor)
                }),
                expected.len()
            );
            // The first block type selects the tag. A later block type
            // can share those same trees under a different context mode.
            for first in 0..4 {
                let mut header = header(0);
                header.literal_context_modes = vec![first, mode];
                header.literal_context_map = map.repeat(2);
                header.num_literal_trees = trees.len() as u16;
                let codes = CompressedTrees {
                    literal: trees.to_vec(),
                    command: vec![PrefixCode::single(0)],
                    distance: vec![PrefixCode::single(0)],
                };
                let compressed = CompressedBlock::new(header, codes, expected.len());
                let block = super::LiteralBlock::new(&compressed.header, &compressed.trees, 1);
                let mut actual = [0; 1024];
                let mut bulk_reader = BitReader::default();
                let mut bits = super::BulkReader::new(&bulk_reader, &input);
                bits = block.decode_long(&mut actual, previous, bits);
                let mut consumed = input.len() - bits.finish(&mut bulk_reader);
                bulk_reader.return_lookahead(0, &mut consumed);
                assert_eq!(actual, expected);
                assert_eq!(consumed, cursor);
                assert_eq!(
                    bulk_reader.peek16(&input[consumed..]),
                    reader.peek16(&input[cursor..])
                );
            }
        }
    }

    #[test]
    fn uniform_literal_maps_take_the_single_tree_path() {
        let input: [u8; 2048] = std::array::from_fn(|i| (i * 73 + i / 5) as u8);
        let mut full_lengths = [8_u8; 256];
        full_lengths[0] = 7;
        full_lengths[254] = 9;
        full_lengths[255] = 9;
        let trees = [
            PrefixCode::from_code_lengths(&[8; 256]).unwrap(),
            PrefixCode::from_code_lengths(&[7; 128]).unwrap(),
            PrefixCode::single(243),
            PrefixCode::from_code_lengths(&full_lengths).unwrap(),
        ];
        for mode_bits in 0..4 {
            let mode = super::LiteralContextMode::from_bits(mode_bits);
            let mut tagged = trees.to_vec();
            for tree in &mut tagged {
                tree.tag_literals(mode);
            }
            for (index, tree) in trees.iter().enumerate() {
                let map = [index as u8; 64];
                let block = super::LiteralBlock {
                    mode,
                    tagged: true,
                    map: &map,
                    trees: &tagged,
                };
                let mut expected = [0_u8; 256];
                let mut reader = BitReader::default();
                let mut cursor = 0;
                for byte in &mut expected {
                    *byte = tree.decode(&mut reader, &input, &mut cursor).unwrap() as u8;
                }
                let mut actual = [0_u8; 256];
                let mut bulk_reader = BitReader::default();
                let bits = super::BulkReader::new(&bulk_reader, &input);
                let bits = block.decode_long(&mut actual, (197, 62), bits);
                let mut consumed = input.len() - bits.finish(&mut bulk_reader);
                bulk_reader.return_lookahead(0, &mut consumed);
                assert_eq!(actual, expected);
                assert_eq!(consumed, cursor);

                let mut incremental = [0_u8; 256];
                let mut reader = BitReader::default();
                let mut cursor = 0;
                assert_eq!(
                    block.decode(&mut incremental, (197, 62), |tree| {
                        tree.decode(&mut reader, &input, &mut cursor)
                    }),
                    incremental.len()
                );
                assert_eq!(incremental, expected);
            }
        }
    }

    #[test]
    fn switches_command_and_distance_trees_across_input_splits() {
        let switching = || BlockPartition {
            num_types: 2,
            type_code: Some(PrefixCode::single(1)), // Next type.
            length_code: Some(PrefixCode::single(19)), // Eight extra bits.
            first_length: Some(1),
        };
        for split in 0..=2 {
            let mut header = header(4);
            header.command_partition = switching();
            header.distance_partition = switching();
            header.num_distance_trees = 2;
            header.distance_context_map = vec![0, 0, 0, 0, 0, 1, 0, 0];
            // Copy two bytes at distance one, then three at distance four.
            let mut codes = trees(0, 128, 16);
            codes.command.push(PrefixCode::single(129));
            codes.distance.push(PrefixCode::single(19));
            let mut block = CompressedBlock::new(header, codes, 5);
            let mut history = History::new(10);
            history.push_slice(b"ab");
            let mut reader = BitReader::default();
            let mut recent = RecentDistances::default();
            let mut output = [0; 5];
            let input = [0; 2];
            let mut written = 0;
            for chunk in [&input[..split], &input[split..]] {
                let mut cursor = 0;
                let result = block
                    .process(
                        &mut reader,
                        chunk,
                        &mut cursor,
                        &mut output[written..],
                        &mut history,
                        &mut recent,
                    )
                    .unwrap();
                assert_eq!(cursor, chunk.len());
                written += result.produced;
                if result.status == CompressedStatus::Done {
                    break;
                }
                assert_eq!(result.status, CompressedStatus::NeedInput);
                assert_eq!(written, 2);
            }
            assert_eq!(&output, b"bbabb");
        }
    }

    #[test]
    fn final_command_may_end_after_literals() {
        let mut block = CompressedBlock::new(header(0), trees(b'A' as u16, 8, 0), 1);
        let mut reader = BitReader::default();
        let mut input_cursor = 0;
        let mut output = [0; 1];
        let mut history = History::new(10);
        let mut recent = RecentDistances::default();

        let result = block
            .process(
                &mut reader,
                &[],
                &mut input_cursor,
                &mut output,
                &mut history,
                &mut recent,
            )
            .unwrap();

        assert_eq!(result.status, CompressedStatus::Done);
        assert_eq!(result.produced, 1);
        assert_eq!(&output, b"A");
    }

    #[test]
    fn literal_run_resumes_after_output_then_input_exhaustion() {
        let mut codes = trees(0, 40, 0); // Insert five literals, then end the metablock.
        codes.literal[0] = PrefixCode::from_code_lengths(&[2; 4]).unwrap();
        let mut block = CompressedBlock::new(header(0), codes, 5);
        let mut reader = BitReader::default();
        let mut history = History::new(10);
        let mut recent = RecentDistances::default();
        let mut output = [0; 5];
        let mut cursor = 0;
        let mut run = |input: &[u8], cursor: &mut usize, output: &mut [u8]| {
            block
                .process(
                    &mut reader,
                    input,
                    cursor,
                    output,
                    &mut history,
                    &mut recent,
                )
                .unwrap()
        };
        let first = run(&[0b11011000], &mut cursor, &mut output[..2]);
        assert_eq!(
            (first.status, first.produced, cursor),
            (CompressedStatus::NeedOutput, 2, 1)
        );
        cursor = 0;
        let second = run(&[], &mut cursor, &mut output[2..]);
        assert_eq!(
            (second.status, second.produced),
            (CompressedStatus::NeedInput, 2)
        );
        let last = run(&[2, 0xff], &mut cursor, &mut output[4..]);
        assert_eq!(
            (last.status, last.produced, cursor),
            (CompressedStatus::Done, 1, 1)
        );
        assert_eq!(output, [0, 1, 2, 3, 1]);
        assert_eq!(history.previous_bytes(), (1, 3));
    }

    #[test]
    fn implicit_distance_executes_overlapping_copy() {
        let mut block = CompressedBlock::new(header(0), trees(b'x' as u16, 32, 0), 6);
        let mut reader = BitReader::default();
        let mut input_cursor = 0;
        let mut output = [0; 6];
        let mut history = History::new(10);
        let mut recent = RecentDistances::default();

        let result = block
            .process(
                &mut reader,
                &[],
                &mut input_cursor,
                &mut output,
                &mut history,
                &mut recent,
            )
            .unwrap();

        assert_eq!(result.status, CompressedStatus::Done);
        assert_eq!(&output, b"xxxxxx");
    }

    #[test]
    fn explicit_zero_does_not_shift_the_next_recent_distance() {
        let mut codes = trees(0, 128, 0);
        codes.distance[0] = PrefixCode::from_code_lengths(&[1, 1]).unwrap();
        let mut block = CompressedBlock::new(header(0), codes, 4);
        let mut history = History::new(10);
        history.push_slice(b"abcdefghijk");
        let mut recent = RecentDistances::default();
        let mut output = [0; 4];
        // Two length-two copies: symbol 0 reuses distance 4, then symbol 1
        // must still select distance 11 rather than a duplicate of 4.
        let result = block
            .process(
                &mut BitReader::default(),
                &[0b10],
                &mut 0,
                &mut output,
                &mut history,
                &mut recent,
            )
            .unwrap();
        assert_eq!(result.status, CompressedStatus::Done);
        assert_eq!(&output, b"hicd");
        assert_eq!(recent.last(), 11);
    }

    #[test]
    fn explicit_direct_distance_updates_recent_ring() {
        let mut block = CompressedBlock::new(header(4), trees(0, 128, 16), 2);
        let mut reader = BitReader::default();
        let mut input_cursor = 0;
        let mut output = [0; 2];
        let mut history = History::new(10);
        history.push_slice(b"abc");
        let mut recent = RecentDistances::default();

        let result = block
            .process(
                &mut reader,
                &[],
                &mut input_cursor,
                &mut output,
                &mut history,
                &mut recent,
            )
            .unwrap();

        assert_eq!(result.status, CompressedStatus::Done);
        assert_eq!(&output, b"cc");
        assert_eq!(recent.last(), 1);
    }

    #[test]
    fn resumes_copy_when_output_fills() {
        let mut block = CompressedBlock::new(header(0), trees(b'x' as u16, 32, 0), 6);
        let mut reader = BitReader::default();
        let mut input_cursor = 0;
        let mut first = [0; 5];
        let mut history = History::new(10);
        let mut recent = RecentDistances::default();

        let first_result = block
            .process(
                &mut reader,
                &[],
                &mut input_cursor,
                &mut first,
                &mut history,
                &mut recent,
            )
            .unwrap();
        assert_eq!(first_result.status, CompressedStatus::NeedOutput);
        assert_eq!(&first, b"xxxxx");

        let mut second = [0; 1];
        let second_result = block
            .process(
                &mut reader,
                &[],
                &mut input_cursor,
                &mut second,
                &mut history,
                &mut recent,
            )
            .unwrap();
        assert_eq!(second_result.status, CompressedStatus::Done);
        assert_eq!(&second, b"x");
    }

    #[test]
    fn rejects_command_that_would_exceed_metablock_length() {
        let mut block = CompressedBlock::new(header(0), trees(b'x' as u16, 32, 0), 3);
        let mut reader = BitReader::default();
        let mut input_cursor = 0;
        let mut output = [0; 3];
        let mut history = History::new(10);
        let mut recent = RecentDistances::default();

        assert_eq!(
            block.process(
                &mut reader,
                &[],
                &mut input_cursor,
                &mut output,
                &mut history,
                &mut recent,
            ),
            Err(CompressedBlockError::MetaBlockOverflow)
        );
    }

    #[test]
    fn executes_dictionary_reference_without_caching_distance() {
        let mut block = CompressedBlock::new(header(1), trees(0, 130, 16), 4);
        let mut reader = BitReader::default();
        let mut input_cursor = 0;
        let mut history = History::new(10);
        let mut recent = RecentDistances::default();

        // Pause before the word and inside it. Only the first four bytes of
        // the transform buffer belong to this command.
        for (i, expected) in [b"".as_slice(), b"t", b"im", b"e"].into_iter().enumerate() {
            let mut output = [0xa5; 4];
            let capacity = if i == 3 { output.len() } else { expected.len() };
            let result = block
                .process(
                    &mut reader,
                    &[],
                    &mut input_cursor,
                    &mut output[..capacity],
                    &mut history,
                    &mut recent,
                )
                .unwrap();
            assert_eq!(
                result.status,
                if i == 3 {
                    CompressedStatus::Done
                } else {
                    CompressedStatus::NeedOutput
                }
            );
            assert_eq!(&output[..result.produced], expected);
            assert!(output[result.produced..].iter().all(|&byte| byte == 0xa5));
        }
        assert_eq!(recent.last(), 4);
        assert_eq!(history.previous_bytes(), (b'e', b'm'));
    }
}
