use super::bit_reader::BitReader;
use super::block_state::BlockState;
use super::command::{CommandDecoder, distance_context};
use super::compressed_header::CompressedHeader;
use super::compressed_trees::CompressedTrees;
use super::context::LiteralContextMode;
use super::dictionary::{self, DictionaryError};
use super::distance::{DistanceDecoder, DistanceError, RecentDistances};
use super::history::{HistoryError, Output};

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
    header: CompressedHeader,
    trees: CompressedTrees,
    literal_blocks: BlockState,
    command_blocks: BlockState,
    distance_blocks: BlockState,
    dictionary_output: Option<DictionaryOutput>,
    remaining: usize,
    phase: Phase,
}

#[derive(Debug)]
struct DictionaryOutput {
    bytes: Vec<u8>,
    offset: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Command(Option<CommandDecoder>),
    Literals {
        remaining: usize,
        copy_length: usize,
        implicit_distance_zero: bool,
    },
    Distance {
        copy_length: usize,
        symbol: Option<u16>,
    },
    Copy {
        remaining: usize,
        distance: usize,
    },
    Dictionary,
    Done,
}

impl CompressedBlock {
    pub(super) fn new(header: CompressedHeader, trees: CompressedTrees, length: usize) -> Self {
        Self {
            literal_blocks: BlockState::new(&header.literal_partition),
            command_blocks: BlockState::new(&header.command_partition),
            distance_blocks: BlockState::new(&header.distance_partition),
            header,
            trees,
            dictionary_output: None,
            remaining: length,
            phase: Phase::Command(None),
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
        let progress = |end, status| CompressedProgress {
            produced: end - start,
            status,
        };

        loop {
            match self.phase {
                Phase::Command(pending) => {
                    let decoder = if let Some(decoder) = pending {
                        decoder
                    } else {
                        if self.remaining == 0 {
                            self.phase = Phase::Done;
                            continue;
                        }

                        let Some(block_type) = self.command_blocks.current(
                            &self.header.command_partition,
                            reader,
                            input,
                            input_cursor,
                        ) else {
                            return Ok(progress(output_cursor, CompressedStatus::NeedInput));
                        };
                        let tree = &self.trees.command[usize::from(block_type)];
                        let Some(symbol) = tree.decode(reader, input, input_cursor) else {
                            return Ok(progress(output_cursor, CompressedStatus::NeedInput));
                        };
                        self.command_blocks
                            .consume(&self.header.command_partition, 1);
                        CommandDecoder::new(symbol)
                    };
                    let Some(command) = decoder.decode(reader, input, input_cursor) else {
                        self.phase = Phase::Command(Some(decoder));
                        return Ok(progress(output_cursor, CompressedStatus::NeedInput));
                    };
                    if command.insert_length > self.remaining {
                        return Err(CompressedBlockError::MetaBlockOverflow);
                    }
                    self.phase = Phase::Literals {
                        remaining: command.insert_length,
                        copy_length: command.copy_length,
                        implicit_distance_zero: command.implicit_distance_zero,
                    };
                }
                Phase::Literals {
                    remaining,
                    copy_length,
                    implicit_distance_zero,
                } => {
                    if remaining == 0 {
                        if self.remaining == 0 {
                            self.phase = Phase::Done;
                            continue;
                        }
                        if implicit_distance_zero {
                            self.begin_copy(
                                copy_length,
                                recent_distances.last(),
                                history.distance_limit(output_cursor),
                            )?;
                        } else {
                            self.phase = Phase::Distance {
                                copy_length,
                                symbol: None,
                            };
                        }
                        continue;
                    }

                    if output_cursor == output.len() {
                        return Ok(progress(output_cursor, CompressedStatus::NeedOutput));
                    }

                    let Some(block_type) = self.literal_blocks.current(
                        &self.header.literal_partition,
                        reader,
                        input,
                        input_cursor,
                    ) else {
                        return Ok(progress(output_cursor, CompressedStatus::NeedInput));
                    };
                    let partition = &self.header.literal_partition;
                    let count = remaining
                        .min(output.len() - output_cursor)
                        .min(self.literal_blocks.remaining().unwrap_or(usize::MAX));
                    let block = usize::from(block_type);
                    let mode =
                        LiteralContextMode::from_bits(self.header.literal_context_modes[block]);
                    let trees = &self.trees.literal;
                    let start = output_cursor;
                    let (mut prev, mut prev2) = history.context(&output[..start]);
                    for byte in &mut output[start..start + count] {
                        let tree = if trees.len() == 1 {
                            &trees[0]
                        } else {
                            let context = usize::from(mode.id(prev, prev2));
                            let index = self.header.literal_context_map[block * 64 + context];
                            &trees[usize::from(index)]
                        };
                        let Some(literal) = tree.decode(reader, input, input_cursor) else {
                            break;
                        };
                        *byte = literal as u8;
                        (prev, prev2) = (*byte, prev);
                        output_cursor += 1;
                    }
                    let produced = output_cursor - start;
                    self.literal_blocks.consume(partition, produced);
                    self.remaining -= produced;
                    self.phase = Phase::Literals {
                        remaining: remaining - produced,
                        copy_length,
                        implicit_distance_zero,
                    };
                    if produced < count {
                        return Ok(progress(output_cursor, CompressedStatus::NeedInput));
                    }
                }
                Phase::Distance {
                    copy_length,
                    symbol,
                } => {
                    let symbol = if let Some(symbol) = symbol {
                        symbol
                    } else {
                        let Some(block_type) = self.distance_blocks.current(
                            &self.header.distance_partition,
                            reader,
                            input,
                            input_cursor,
                        ) else {
                            return Ok(progress(output_cursor, CompressedStatus::NeedInput));
                        };
                        let context = distance_context(copy_length);
                        let map_index = usize::from(block_type) * 4 + usize::from(context);
                        let tree_index = usize::from(self.header.distance_context_map[map_index]);
                        let tree = &self.trees.distance[tree_index];
                        let Some(symbol) = tree.decode(reader, input, input_cursor) else {
                            return Ok(progress(output_cursor, CompressedStatus::NeedInput));
                        };
                        self.distance_blocks
                            .consume(&self.header.distance_partition, 1);
                        symbol
                    };
                    let decoder = DistanceDecoder::new(
                        symbol,
                        self.header.distance_postfix_bits,
                        self.header.num_direct_distance_codes,
                        recent_distances,
                    )?;
                    let Some(distance) = decoder.decode(reader, input, input_cursor) else {
                        self.phase = Phase::Distance {
                            copy_length,
                            symbol: Some(symbol),
                        };
                        return Ok(progress(output_cursor, CompressedStatus::NeedInput));
                    };
                    let is_lz77 = self.begin_copy(
                        copy_length,
                        distance.value,
                        history.distance_limit(output_cursor),
                    )?;
                    if distance.should_push && is_lz77 {
                        recent_distances.push(distance.value);
                    }
                }
                Phase::Copy {
                    remaining,
                    distance,
                } => {
                    if output_cursor == output.len() {
                        return Ok(progress(output_cursor, CompressedStatus::NeedOutput));
                    }

                    let produced = history.copy_at(output, output_cursor, distance, remaining)?;
                    output_cursor += produced;
                    self.remaining -= produced;
                    self.phase = if produced == remaining {
                        Phase::Command(None)
                    } else {
                        Phase::Copy {
                            remaining: remaining - produced,
                            distance,
                        }
                    };
                }
                Phase::Dictionary => {
                    if output_cursor == output.len() {
                        return Ok(progress(output_cursor, CompressedStatus::NeedOutput));
                    }

                    let dictionary = self
                        .dictionary_output
                        .as_ref()
                        .expect("dictionary output is initialized before dictionary phase");
                    let produced = (dictionary.bytes.len() - dictionary.offset)
                        .min(output.len() - output_cursor);
                    let end = dictionary.offset + produced;
                    let bytes = &dictionary.bytes[dictionary.offset..end];
                    output[output_cursor..output_cursor + produced].copy_from_slice(bytes);
                    output_cursor += produced;
                    self.remaining -= produced;

                    let dictionary = self
                        .dictionary_output
                        .as_mut()
                        .expect("dictionary output remains initialized while draining it");
                    dictionary.offset = end;
                    if dictionary.offset == dictionary.bytes.len() {
                        self.dictionary_output = None;
                        self.phase = Phase::Command(None);
                    }
                }
                Phase::Done => {
                    return Ok(progress(output_cursor, CompressedStatus::Done));
                }
            }
        }
    }

    fn begin_copy(
        &mut self,
        copy_length: usize,
        distance: usize,
        max_backward_distance: usize,
    ) -> Result<bool, CompressedBlockError> {
        if distance > max_backward_distance {
            let bytes = dictionary::transform(distance, copy_length, max_backward_distance)?;
            if bytes.len() > self.remaining {
                return Err(CompressedBlockError::MetaBlockOverflow);
            }
            self.dictionary_output = Some(DictionaryOutput { bytes, offset: 0 });
            self.phase = Phase::Dictionary;
            return Ok(false);
        }

        if copy_length > self.remaining {
            return Err(CompressedBlockError::MetaBlockOverflow);
        }
        self.phase = Phase::Copy {
            remaining: copy_length,
            distance,
        };
        Ok(true)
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
        let mut output = [0; 4];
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
        assert_eq!(&output, b"time");
        assert_eq!(recent.last(), 4);
        assert_eq!(history.previous_bytes(), (b'e', b'm'));
    }
}
