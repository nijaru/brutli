use super::bit_reader::BitReader;
use super::compressed_block::{
    CompressedBlock, CompressedBlockError, CompressedProgress, CompressedStatus,
};
use super::compressed_header::{CompressedHeader, CompressedHeaderDecoder, CompressedHeaderError};
use super::compressed_trees::CompressedTreesDecoder;
use super::distance::RecentDistances;
use super::history::Output;
use super::prefix_code_decoder::PrefixCodeDecoderError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompressedMetaBlockError {
    Header(CompressedHeaderError),
    Trees(PrefixCodeDecoderError),
    Data(CompressedBlockError),
}

impl From<CompressedHeaderError> for CompressedMetaBlockError {
    fn from(error: CompressedHeaderError) -> Self {
        Self::Header(error)
    }
}

impl From<CompressedBlockError> for CompressedMetaBlockError {
    fn from(error: CompressedBlockError) -> Self {
        Self::Data(error)
    }
}

#[derive(Debug)]
pub(super) struct CompressedMetaBlockDecoder {
    length: usize,
    state: State,
}

// Header parsing, tree construction and execution never overlap. Keep only
// the active phase's storage, including across incremental calls.
#[derive(Debug)]
enum State {
    Header(CompressedHeaderDecoder),
    Trees(CompressedHeader, CompressedTreesDecoder),
    Data(CompressedBlock),
    Done,
}

impl CompressedMetaBlockDecoder {
    pub(super) fn new(length: usize) -> Self {
        assert!(length != 0);
        Self {
            length,
            state: State::Header(CompressedHeaderDecoder::default()),
        }
    }

    pub(super) fn process(
        &mut self,
        reader: &mut BitReader,
        input: &[u8],
        input_cursor: &mut usize,
        output: Output<'_>,
        recent_distances: &mut RecentDistances,
    ) -> Result<CompressedProgress, CompressedMetaBlockError> {
        loop {
            match &mut self.state {
                State::Header(decoder) => {
                    let Some(header) = decoder.decode(reader, input, input_cursor)? else {
                        return Ok(CompressedProgress {
                            produced: 0,
                            status: CompressedStatus::NeedInput,
                        });
                    };
                    let trees = CompressedTreesDecoder::new(&header);
                    self.state = State::Trees(header, trees);
                }
                State::Trees(_, decoder) => {
                    let Some(trees) = decoder
                        .decode(reader, input, input_cursor)
                        .map_err(CompressedMetaBlockError::Trees)?
                    else {
                        return Ok(CompressedProgress {
                            produced: 0,
                            status: CompressedStatus::NeedInput,
                        });
                    };
                    let State::Trees(header, _) = core::mem::replace(&mut self.state, State::Done)
                    else {
                        unreachable!()
                    };
                    self.state = State::Data(CompressedBlock::new(header, trees, self.length));
                }
                State::Data(block) => {
                    let progress =
                        block.run(reader, input, input_cursor, output, recent_distances)?;
                    if progress.status == CompressedStatus::Done {
                        self.state = State::Done;
                    }
                    return Ok(progress);
                }
                State::Done => {
                    return Ok(CompressedProgress {
                        produced: 0,
                        status: CompressedStatus::Done,
                    });
                }
            }
        }
    }
}
