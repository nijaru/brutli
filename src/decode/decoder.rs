use super::bit_reader::BitReader;
use super::compressed_block::CompressedStatus;
use super::compressed_metablock::{CompressedMetaBlockDecoder, CompressedMetaBlockError};
use super::distance::RecentDistances;
use super::history::{History, Output};
use super::metablock_header::{MetaBlockHeaderDecoder, MetaBlockHeaderError, MetaBlockKind};
use super::stream_header::{StreamHeaderDecoder, StreamHeaderError};

use crate::{Progress, Status};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DecodeError {
    StreamHeader(StreamHeaderError),
    MetaBlockHeader(MetaBlockHeaderError),
    Compressed(CompressedMetaBlockError),
    NonZeroFinalPadding,
    WindowLimitExceeded {
        window_bits: u8,
        max_window_bits: u8,
    },
}

impl From<StreamHeaderError> for DecodeError {
    fn from(error: StreamHeaderError) -> Self {
        Self::StreamHeader(error)
    }
}

impl From<MetaBlockHeaderError> for DecodeError {
    fn from(error: MetaBlockHeaderError) -> Self {
        Self::MetaBlockHeader(error)
    }
}

impl From<CompressedMetaBlockError> for DecodeError {
    fn from(error: CompressedMetaBlockError) -> Self {
        Self::Compressed(error)
    }
}

#[derive(Debug)]
pub(super) struct Decoder {
    reader: BitReader,
    stream_header: StreamHeaderDecoder,
    metablock_header: MetaBlockHeaderDecoder,
    phase: Phase,
    max_window_bits: u8,
    history: Option<History>,
    recent_distances: RecentDistances,
}

// Keep the active decoder inline: switching blocks must not allocate.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Default)]
enum Phase {
    #[default]
    StreamHeader,
    MetaBlockHeader,
    Compressed {
        decoder: CompressedMetaBlockDecoder,
        is_last: bool,
    },
    Uncompressed {
        remaining: usize,
    },
    Metadata {
        remaining: usize,
        is_last: bool,
    },
    Done,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::with_max_window_bits(super::RFC7932_MAX_WINDOW_BITS)
    }
}

impl Decoder {
    pub(super) fn with_max_window_bits(max_window_bits: u8) -> Self {
        Self {
            reader: BitReader::default(),
            stream_header: StreamHeaderDecoder::default(),
            metablock_header: MetaBlockHeaderDecoder::default(),
            phase: Phase::default(),
            max_window_bits,
            history: None,
            recent_distances: RecentDistances::default(),
        }
    }

    pub(super) fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<Progress, DecodeError> {
        let result = self.run(input, output, 0, |_, _, _| {})?;
        if let Some(history) = &mut self.history {
            history.commit(&output[..result.produced], result.status == Status::Done);
        }
        Ok(result)
    }

    pub(super) fn decode_all(
        mut self,
        input: &[u8],
        output: &mut Vec<u8>,
        limit: usize,
    ) -> Result<Progress, DecodeError> {
        // The prefix stays available for back-references, so no ring commit
        // is needed. Bound speculative growth even for a large declared block.
        const STEP: usize = 128 * 1024;
        let grow = |out: &mut Vec<u8>, start: usize, length: usize| {
            let end = start.saturating_add(length.min(STEP)).min(limit);
            if end > out.len() {
                out.resize(end, 0);
            }
        };
        let mut consumed = 0;
        let mut produced = 0;
        loop {
            let result = self.run(&input[consumed..], output, produced, grow)?;
            consumed += result.consumed;
            produced = result.produced;
            if result.status != Status::NeedOutput || produced == limit {
                output.truncate(produced);
                return Ok(Progress { consumed, ..result });
            }
            grow(output, produced, STEP);
        }
    }

    fn run<B: AsMut<[u8]> + ?Sized>(
        &mut self,
        input: &[u8],
        output: &mut B,
        mut output_cursor: usize,
        prepare: impl Fn(&mut B, usize, usize),
    ) -> Result<Progress, DecodeError> {
        let mut input_cursor = 0;

        loop {
            match self.phase {
                Phase::StreamHeader => {
                    let Some(header) =
                        self.stream_header
                            .decode(&mut self.reader, input, &mut input_cursor)?
                    else {
                        return Ok(Progress {
                            consumed: input_cursor,
                            produced: output_cursor,
                            status: Status::NeedInput,
                        });
                    };

                    let window_bits = header.window_bits();
                    if window_bits > self.max_window_bits {
                        return Err(DecodeError::WindowLimitExceeded {
                            window_bits,
                            max_window_bits: self.max_window_bits,
                        });
                    }
                    self.history = Some(History::new(window_bits));
                    self.phase = Phase::MetaBlockHeader;
                }
                Phase::MetaBlockHeader => {
                    let Some(header) =
                        self.metablock_header
                            .decode(&mut self.reader, input, &mut input_cursor)?
                    else {
                        return Ok(Progress {
                            consumed: input_cursor,
                            produced: output_cursor,
                            status: Status::NeedInput,
                        });
                    };

                    if let MetaBlockKind::Compressed { length }
                    | MetaBlockKind::Uncompressed { length } = header.kind
                    {
                        prepare(output, output_cursor, length);
                    }
                    self.phase = match header.kind {
                        MetaBlockKind::End => Phase::Done,
                        MetaBlockKind::Compressed { length } => Phase::Compressed {
                            decoder: CompressedMetaBlockDecoder::new(length),
                            is_last: header.is_last,
                        },
                        MetaBlockKind::Uncompressed { length } => {
                            Phase::Uncompressed { remaining: length }
                        }
                        MetaBlockKind::Metadata { length } => Phase::Metadata {
                            remaining: length,
                            is_last: header.is_last,
                        },
                    };
                }
                Phase::Compressed {
                    ref mut decoder,
                    is_last,
                } => {
                    let progress = decoder.process(
                        &mut self.reader,
                        input,
                        &mut input_cursor,
                        Output {
                            bytes: output.as_mut(),
                            start: output_cursor,
                            history: self
                                .history
                                .as_ref()
                                .expect("stream header initializes history"),
                        },
                        &mut self.recent_distances,
                    )?;
                    output_cursor += progress.produced;

                    match progress.status {
                        CompressedStatus::NeedInput => {
                            return Ok(Progress {
                                consumed: input_cursor,
                                produced: output_cursor,
                                status: Status::NeedInput,
                            });
                        }
                        CompressedStatus::NeedOutput => {
                            return Ok(Progress {
                                consumed: input_cursor,
                                produced: output_cursor,
                                status: Status::NeedOutput,
                            });
                        }
                        CompressedStatus::Done => {
                            if is_last {
                                if !self.reader.align_to_byte_with_zero_fill() {
                                    return Err(DecodeError::NonZeroFinalPadding);
                                }
                                self.phase = Phase::Done;
                            } else {
                                self.phase = Phase::MetaBlockHeader;
                            }
                        }
                    }
                }
                Phase::Uncompressed { remaining } => {
                    let output = output.as_mut();
                    if remaining == 0 {
                        self.phase = Phase::MetaBlockHeader;
                        continue;
                    }

                    if output_cursor == output.len() {
                        return Ok(Progress {
                            consumed: input_cursor,
                            produced: output_cursor,
                            status: Status::NeedOutput,
                        });
                    }

                    if input_cursor == input.len() {
                        return Ok(Progress {
                            consumed: input_cursor,
                            produced: output_cursor,
                            status: Status::NeedInput,
                        });
                    }

                    let count = remaining
                        .min(input.len() - input_cursor)
                        .min(output.len() - output_cursor);
                    let input_end = input_cursor + count;
                    let output_end = output_cursor + count;
                    let bytes = &input[input_cursor..input_end];
                    output[output_cursor..output_end].copy_from_slice(bytes);
                    input_cursor = input_end;
                    output_cursor = output_end;
                    self.phase = Phase::Uncompressed {
                        remaining: remaining - count,
                    };
                }
                Phase::Metadata { remaining, is_last } => {
                    if remaining == 0 {
                        self.phase = if is_last {
                            Phase::Done
                        } else {
                            Phase::MetaBlockHeader
                        };
                        continue;
                    }

                    if input_cursor == input.len() {
                        return Ok(Progress {
                            consumed: input_cursor,
                            produced: output_cursor,
                            status: Status::NeedInput,
                        });
                    }

                    let count = remaining.min(input.len() - input_cursor);
                    input_cursor += count;
                    self.phase = Phase::Metadata {
                        remaining: remaining - count,
                        is_last,
                    };
                }
                Phase::Done => {
                    return Ok(Progress {
                        consumed: input_cursor,
                        produced: output_cursor,
                        status: Status::Done,
                    });
                }
            }
        }
    }

    #[cfg(test)]
    fn history_previous_bytes(&self) -> Option<(u8, u8)> {
        self.history.as_ref().map(History::previous_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::{Decoder, Status};

    #[derive(Default)]
    struct Bits {
        bits: Vec<bool>,
    }

    impl Bits {
        fn push(&mut self, value: u64, count: u8) {
            for bit in 0..count {
                self.bits.push((value >> bit) & 1 != 0);
            }
        }

        fn align_zero(&mut self) {
            while !self.bits.len().is_multiple_of(8) {
                self.bits.push(false);
            }
        }

        fn simple_single(&mut self, symbol: u16, symbol_bits: u8) {
            self.push(1, 2); // simple prefix code
            self.push(0, 2); // one symbol
            self.push(u64::from(symbol), symbol_bits);
        }

        fn into_bytes(self) -> Vec<u8> {
            let mut bytes = vec![0; self.bits.len().div_ceil(8)];
            for (index, bit) in self.bits.into_iter().enumerate() {
                if bit {
                    bytes[index / 8] |= 1 << (index % 8);
                }
            }
            bytes
        }
    }

    fn empty_stream() -> Vec<u8> {
        let mut bits = Bits::default();
        bits.push(0, 1); // WBITS = 16
        bits.push(1, 1); // ISLAST
        bits.push(1, 1); // ISLASTEMPTY
        bits.align_zero();
        bits.into_bytes()
    }

    fn uncompressed_stream(payload: &[u8]) -> Vec<u8> {
        assert!(!payload.is_empty());
        assert!(payload.len() <= u16::MAX as usize + 1);

        let mut bits = Bits::default();
        bits.push(0, 1); // WBITS = 16
        bits.push(0, 1); // ISLAST
        bits.push(0, 2); // MNIBBLES = 4
        bits.push((payload.len() - 1) as u64, 16); // MLEN - 1
        bits.push(1, 1); // ISUNCOMPRESSED
        bits.align_zero();

        let mut bytes = bits.into_bytes();
        bytes.extend_from_slice(payload);
        bytes.push(0b0000_0011); // final empty metablock at a byte boundary
        bytes
    }

    fn metadata_then_end(payload: &[u8]) -> Vec<u8> {
        assert!(!payload.is_empty());
        assert!(payload.len() <= 256);

        let mut bits = Bits::default();
        bits.push(0, 1); // WBITS = 16
        bits.push(0, 1); // ISLAST
        bits.push(3, 2); // metadata marker
        bits.push(0, 1); // reserved
        bits.push(1, 2); // one metadata length byte
        bits.push((payload.len() - 1) as u64, 8);
        bits.align_zero();

        let mut bytes = bits.into_bytes();
        bytes.extend_from_slice(payload);
        bytes.push(0b0000_0011); // final empty metablock
        bytes
    }

    fn compressed_literal_stream(literal: u8) -> Vec<u8> {
        let mut bits = Bits::default();
        bits.push(0, 1); // WBITS = 16
        bits.push(1, 1); // ISLAST
        bits.push(0, 1); // ISLASTEMPTY
        bits.push(0, 2); // MNIBBLES = 4
        bits.push(0, 16); // MLEN - 1 = 0, one output byte

        bits.push(0, 1); // one literal block type
        bits.push(0, 1); // one command block type
        bits.push(0, 1); // one distance block type
        bits.push(0, 2); // NPOSTFIX
        bits.push(0, 4); // NDIRECT
        bits.push(0, 2); // literal context mode LSB6
        bits.push(0, 1); // one literal tree
        bits.push(0, 1); // one distance tree

        bits.simple_single(u16::from(literal), 8); // literal tree
        bits.simple_single(8, 10); // insert 1, copy 2, implicit distance zero
        bits.simple_single(0, 6); // distance tree, unused by final command
        bits.align_zero();
        bits.into_bytes()
    }

    #[test]
    fn window_limit_is_checked_before_history_initialization() {
        let mut decoder = Decoder::with_max_window_bits(15);
        assert_eq!(
            decoder.process(&[], &mut []).unwrap().status,
            Status::NeedInput
        );
        assert_eq!(
            decoder.process(&empty_stream(), &mut []),
            Err(super::DecodeError::WindowLimitExceeded {
                window_bits: 16,
                max_window_bits: 15,
            })
        );
        assert!(decoder.history.is_none());
    }

    #[test]
    fn decodes_empty_stream() {
        let input = empty_stream();
        let mut decoder = Decoder::default();
        let mut output = [];

        let result = decoder.process(&input, &mut output).unwrap();

        assert_eq!(result.status, Status::Done);
        assert_eq!(result.consumed, input.len());
        assert_eq!(result.produced, 0);
        assert!(decoder.history.is_some());
        assert_eq!(decoder.history_previous_bytes(), Some((0, 0)));
    }

    #[test]
    fn copies_uncompressed_metablock_end_to_end() {
        let input = uncompressed_stream(b"brutli");
        let mut decoder = Decoder::default();
        let mut output = [0; 6];

        let result = decoder.process(&input, &mut output).unwrap();

        assert_eq!(result.status, Status::Done);
        assert_eq!(result.consumed, input.len());
        assert_eq!(result.produced, output.len());
        assert_eq!(&output, b"brutli");
        assert_eq!(decoder.history_previous_bytes(), Some((b'i', b'l')));
    }

    #[test]
    fn decodes_compressed_literal_end_to_end() {
        let input = compressed_literal_stream(b'A');
        let mut decoder = Decoder::default();
        let mut output = [0; 1];

        let result = decoder.process(&input, &mut output).unwrap();

        assert_eq!(result.status, Status::Done);
        assert_eq!(result.consumed, input.len());
        assert_eq!(result.produced, 1);
        assert_eq!(&output, b"A");
        assert_eq!(decoder.history_previous_bytes(), Some((b'A', 0)));
    }

    #[test]
    fn compressed_decoder_resumes_across_input_slices() {
        let input = compressed_literal_stream(b'Z');
        let split = input.len() / 2;
        let mut decoder = Decoder::default();
        let mut output = [0; 1];

        let first = decoder.process(&input[..split], &mut output).unwrap();
        assert_eq!(first.status, Status::NeedInput);
        assert_eq!(first.produced, 0);

        let second = decoder
            .process(&input[first.consumed..], &mut output)
            .unwrap();
        assert_eq!(second.status, Status::Done);
        assert_eq!(second.produced, 1);
        assert_eq!(&output, b"Z");
        assert_eq!(first.consumed + second.consumed, input.len());
    }

    #[test]
    fn resumes_when_output_is_full() {
        let input = uncompressed_stream(b"abcdef");
        let mut decoder = Decoder::default();
        let mut first_output = [0; 2];

        let first = decoder.process(&input, &mut first_output).unwrap();

        assert_eq!(first.status, Status::NeedOutput);
        assert_eq!(&first_output, b"ab");

        let mut second_output = [0; 4];
        let second = decoder
            .process(&input[first.consumed..], &mut second_output)
            .unwrap();

        assert_eq!(second.status, Status::Done);
        assert_eq!(&second_output, b"cdef");
        assert_eq!(first.consumed + second.consumed, input.len());
        assert_eq!(decoder.history_previous_bytes(), Some((b'f', b'e')));
    }

    #[test]
    fn resumes_when_input_is_exhausted() {
        let input = uncompressed_stream(b"abcdef");
        let mut decoder = Decoder::default();
        let mut output = [0; 6];

        let first = decoder.process(&input[..2], &mut output).unwrap();

        assert_eq!(first.status, Status::NeedInput);
        assert_eq!(first.consumed, 2);
        assert_eq!(first.produced, 0);

        let second = decoder
            .process(&input[first.consumed..], &mut output)
            .unwrap();

        assert_eq!(second.status, Status::Done);
        assert_eq!(second.produced, output.len());
        assert_eq!(&output, b"abcdef");
        assert_eq!(decoder.history_previous_bytes(), Some((b'f', b'e')));
    }

    #[test]
    fn skips_metadata_without_producing_output_or_history() {
        let input = metadata_then_end(b"metadata");
        let mut decoder = Decoder::default();
        let mut output = [];

        let result = decoder.process(&input, &mut output).unwrap();

        assert_eq!(result.status, Status::Done);
        assert_eq!(result.consumed, input.len());
        assert_eq!(result.produced, 0);
        assert_eq!(decoder.history_previous_bytes(), Some((0, 0)));
    }
}
