//! Internal incremental decoder implementation.

mod bit_reader;
mod block_partition;
mod block_state;
mod command;
mod complex_prefix_code;
mod compressed_block;
mod compressed_header;
mod compressed_metablock;
mod compressed_trees;
pub(crate) mod context;
mod context_map;
mod decoder;
#[cfg(test)]
mod differential_tests;
mod distance;
mod history;
#[cfg(test)]
mod history_model_tests;
#[cfg(test)]
mod malformed_tests;
mod metablock_header;
mod prefix_code;
mod prefix_code_decoder;
#[cfg(test)]
mod reference_tests;
mod simple_prefix_code;
mod stream_header;
mod tree_group;
mod var_len_uint8;

pub(super) const RFC7932_MAX_WINDOW_BITS: u8 = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CoreError {
    InvalidStreamHeader,
    InvalidMetaBlock,
    InvalidCompressedData,
    NonZeroPadding,
    WindowLimitExceeded {
        window_bits: u8,
        max_window_bits: u8,
    },
}

#[derive(Debug)]
pub(crate) struct CoreDecoder {
    inner: decoder::Decoder,
}

impl Default for CoreDecoder {
    fn default() -> Self {
        Self::with_max_window_bits(RFC7932_MAX_WINDOW_BITS)
    }
}

impl CoreDecoder {
    pub(crate) fn with_max_window_bits(max_window_bits: u8) -> Self {
        Self {
            inner: decoder::Decoder::with_max_window_bits(max_window_bits),
        }
    }

    pub(crate) fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<crate::Progress, CoreError> {
        self.inner.process(input, output).map_err(CoreError::from)
    }

    pub(crate) fn decode_all(
        self,
        input: &[u8],
        output: &mut Vec<u8>,
        limit: usize,
    ) -> Result<crate::Progress, CoreError> {
        self.inner
            .decode_all(input, output, limit)
            .map_err(CoreError::from)
    }
}

impl From<decoder::DecodeError> for CoreError {
    fn from(error: decoder::DecodeError) -> Self {
        match error {
            decoder::DecodeError::StreamHeader(_) => CoreError::InvalidStreamHeader,
            decoder::DecodeError::MetaBlockHeader(_) => CoreError::InvalidMetaBlock,
            decoder::DecodeError::Compressed(_) => CoreError::InvalidCompressedData,
            decoder::DecodeError::NonZeroFinalPadding => CoreError::NonZeroPadding,
            decoder::DecodeError::WindowLimitExceeded {
                window_bits,
                max_window_bits,
            } => CoreError::WindowLimitExceeded {
                window_bits,
                max_window_bits,
            },
        }
    }
}

#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_decode(input: &[u8]) {
    const MAX_OUTPUT: usize = 1 << 20;
    const MAX_STEPS: usize = 4096;

    let mut decoder = crate::Decoder::with_output_limit(MAX_OUTPUT);
    let mut input_offset = 0;
    let mut finishing = false;

    for _ in 0..MAX_STEPS {
        let mut output = [0_u8; 4096];
        let result = if finishing {
            decoder.finish(&mut output)
        } else {
            decoder.process(&input[input_offset..], &mut output)
        };
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                let total_output = decoder.total_output();
                output.fill(0xa5);
                assert_eq!(
                    decoder.process(&input[input_offset..], &mut output),
                    Err(error)
                );
                assert_eq!(decoder.finish(&mut output), Err(error));
                assert_eq!(output, [0xa5; 4096]);
                assert_eq!(decoder.total_output(), total_output);
                return;
            }
        };

        input_offset += result.consumed;
        assert!(input_offset <= input.len());
        assert!(decoder.total_output() <= MAX_OUTPUT);

        match result.status {
            crate::Status::Done => return,
            crate::Status::NeedInput => {
                assert_eq!(input_offset, input.len());
                finishing = true;
            }
            crate::Status::NeedOutput => {
                assert!(
                    result.consumed != 0 || result.produced != 0,
                    "decoder stalled while requesting output"
                );
            }
        }
    }

    panic!("decoder exceeded bounded fuzz work");
}
