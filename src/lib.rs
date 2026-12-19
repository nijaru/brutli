//! RFC 7932 Brotli compression and decompression in Rust.
//!
//! Use [`compress`] and [`decompress`] for whole buffers, [`Encoder`] and
//! [`Decoder`] for incremental processing, or [`DecoderReader`] for buffered I/O.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

use std::fmt;

mod decode;
mod dictionary;
mod encode;
mod reader;

pub use reader::DecoderReader;

/// What an incremental encoder or decoder needs next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// All supplied input was consumed. Supply more or call `finish` at EOF.
    NeedInput,
    /// Supply more output space and resubmit any unconsumed input.
    NeedOutput,
    /// The stream is complete. A decoder may leave trailing input unconsumed.
    Done,
}

/// Progress made by one incremental codec call.
#[must_use = "advance the input and output slices by the reported counts"]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// Number of bytes consumed from the supplied input slice.
    pub consumed: usize,
    /// Number of bytes written to the supplied output slice.
    pub produced: usize,
    /// What the codec needs next.
    pub status: Status,
}

/// Errors reported while decoding a Brotli stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecodeError {
    /// The stream/window header is invalid.
    InvalidStreamHeader,
    /// A metablock header or metablock structure is invalid.
    InvalidMetaBlock,
    /// Compressed data within a metablock is invalid.
    InvalidCompressedData,
    /// Final alignment bits that must be zero were non-zero.
    NonZeroPadding,
    /// The stream requests a window larger than the configured limit.
    WindowLimitExceeded {
        /// Window size requested by the stream, expressed as `WBITS`.
        window_bits: u8,
        /// Maximum accepted `WBITS` value.
        max_window_bits: u8,
    },
    /// The caller declared end-of-input before the stream completed.
    UnexpectedEof,
    /// Decoded output would exceed the configured limit.
    OutputLimitExceeded {
        /// Maximum number of decoded bytes allowed.
        limit: usize,
    },
    /// Decoded byte accounting overflowed the platform address space.
    OutputSizeOverflow,
    /// A one-shot decode completed before consuming the full input slice.
    TrailingData {
        /// Number of bytes remaining after the Brotli stream.
        remaining: usize,
    },
}

impl fmt::Display for DecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidStreamHeader => formatter.write_str("invalid Brotli stream header"),
            Self::InvalidMetaBlock => formatter.write_str("invalid Brotli metablock"),
            Self::InvalidCompressedData => formatter.write_str("invalid Brotli compressed data"),
            Self::NonZeroPadding => formatter.write_str("non-zero final Brotli padding"),
            Self::WindowLimitExceeded {
                window_bits,
                max_window_bits,
            } => write!(
                formatter,
                "Brotli stream requests WBITS={window_bits}, exceeding configured maximum {max_window_bits}"
            ),
            Self::UnexpectedEof => formatter.write_str("unexpected end of Brotli input"),
            Self::OutputLimitExceeded { limit } => {
                write!(formatter, "decoded output exceeds limit of {limit} bytes")
            }
            Self::OutputSizeOverflow => formatter.write_str("decoded output size overflow"),
            Self::TrailingData { remaining } => {
                write!(formatter, "{remaining} trailing bytes after Brotli stream")
            }
        }
    }
}

impl std::error::Error for DecodeError {}

/// Resource limits shared by one-shot and incremental decompression.
///
/// The output limit counts bytes across the entire stream. Neither field
/// bounds total process memory, compressed input size or CPU time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecoderLimits {
    /// Maximum number of decoded bytes, including zero for empty streams only.
    pub max_output_size: usize,
    /// Largest accepted RFC 7932 window exponent. Values below 10 reject
    /// every stream; 24 or greater accepts all standard windows.
    pub max_window_bits: u8,
}

/// Incremental RFC 7932 Brotli decoder.
///
/// `Decoder` retains only decoding state between calls. It never stores
/// references to caller-provided input or output buffers. Decode errors are
/// terminal: subsequent calls to [`Self::process`] or [`Self::finish`] return
/// the same error without consuming input or modifying output.
#[derive(Debug, Default)]
pub struct Decoder {
    core: decode::CoreDecoder,
    output_limit: Option<usize>,
    total_output: usize,
    error: Option<DecodeError>,
}

impl Decoder {
    /// Creates a decoder with no decoded-output limit and the full RFC 7932 window range.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a decoder that rejects streams producing more than `limit` bytes.
    #[must_use]
    pub fn with_output_limit(limit: usize) -> Self {
        Self::with_limits(DecoderLimits {
            max_output_size: limit,
            max_window_bits: decode::RFC7932_MAX_WINDOW_BITS,
        })
    }

    /// Creates a decoder that rejects streams whose `WBITS` exceeds `max_window_bits`.
    ///
    /// RFC 7932 defines `WBITS` values from 10 through 24. Values at or above
    /// 24 therefore accept every RFC 7932 window size; values below 10 reject
    /// every valid RFC 7932 stream.
    #[must_use]
    pub fn with_max_window_bits(max_window_bits: u8) -> Self {
        Self {
            core: decode::CoreDecoder::with_max_window_bits(max_window_bits),
            output_limit: None,
            total_output: 0,
            error: None,
        }
    }

    /// Applies the same limits as [`decompress_with_limits`].
    #[must_use]
    pub fn with_limits(limits: DecoderLimits) -> Self {
        Self {
            output_limit: Some(limits.max_output_size),
            ..Self::with_max_window_bits(limits.max_window_bits)
        }
    }

    /// Returns the sum of `produced` from successful calls, excluding any bytes
    /// written by a failing call.
    #[must_use]
    pub fn total_output(&self) -> usize {
        self.total_output
    }

    /// Consumes compressed input and writes decoded bytes into `output`.
    ///
    /// A `NeedInput` result means the supplied input slice was exhausted. A
    /// `NeedOutput` result means the output slice was exhausted. Advance the
    /// corresponding slice by `consumed` or `produced` before calling again.
    /// Discard any output from a failing call; no progress is returned on error.
    pub fn process(&mut self, input: &[u8], output: &mut [u8]) -> Result<Progress, DecodeError> {
        self.process_inner(input, output, false)
    }

    /// Declares that no more compressed input is available and drains output.
    ///
    /// Call this only after all input returned as unconsumed by [`Self::process`]
    /// has been supplied. If the decoder still requires compressed input,
    /// `UnexpectedEof` is returned. If output fills first, call `finish` again
    /// with additional output space.
    pub fn finish(&mut self, output: &mut [u8]) -> Result<Progress, DecodeError> {
        self.process_inner(&[], output, true)
    }

    fn process_inner(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        end_of_input: bool,
    ) -> Result<Progress, DecodeError> {
        if let Some(error) = self.error {
            return Err(error);
        }

        let result = self.advance(input, output, end_of_input);
        if let Err(error) = result {
            self.error = Some(error);
        }
        result
    }

    fn advance(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        end_of_input: bool,
    ) -> Result<Progress, DecodeError> {
        let allowed_output = match self.output_limit {
            Some(limit) => output.len().min(limit.saturating_sub(self.total_output)),
            None => output.len(),
        };

        let progress = self
            .core
            .process(input, &mut output[..allowed_output])
            .map_err(map_core_error)?;

        let total_output = self
            .total_output
            .checked_add(progress.produced)
            .ok_or(DecodeError::OutputSizeOverflow)?;

        match progress.status {
            Status::NeedInput if end_of_input => Err(DecodeError::UnexpectedEof),
            Status::NeedOutput if self.output_limit == Some(total_output) => {
                Err(DecodeError::OutputLimitExceeded {
                    limit: total_output,
                })
            }
            _ => {
                self.total_output = total_output;
                Ok(progress)
            }
        }
    }
}

/// Input modes supported by Brotli encoders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderMode {
    /// General-purpose binary or mixed input.
    Generic,
    /// Natural-language or UTF-8-heavy input. Currently identical to [`Self::Generic`].
    Text,
    /// Font data. Selects font distance parameters at quality 4 and above.
    Font,
}

/// Options controlling one-shot and incremental Brotli encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderOptions {
    /// Quality level from `0` (fastest) through `11` (slowest).
    pub quality: u8,
    /// RFC 7932 window bits from `10` through `24`.
    pub window_bits: u8,
    /// Heuristic mode used by the encoder.
    pub mode: EncoderMode,
}

impl Default for EncoderOptions {
    fn default() -> Self {
        Self {
            quality: 5,
            window_bits: encode::DEFAULT_WINDOW_BITS,
            mode: EncoderMode::Generic,
        }
    }
}

/// Incremental RFC 7932 Brotli encoder.
///
/// `Encoder` retains only encoding state between calls. It never stores
/// references to caller-provided input or output buffers.
#[derive(Debug)]
pub struct Encoder {
    core: encode::stream::StreamEncoder,
}

impl Encoder {
    /// Creates an encoder with the default options (quality 5, `WBITS=22`,
    /// generic mode).
    #[must_use]
    pub fn new() -> Self {
        Self::with_options(EncoderOptions::default())
            .expect("the default RFC 7932 encoder options are valid")
    }

    /// Creates an encoder with explicit options.
    ///
    /// Quality values `0..=11` and RFC 7932 window values `10..=24` are
    /// accepted.
    pub fn with_options(options: EncoderOptions) -> Result<Self, EncodeError> {
        let config = encode::encoder_config(options)?;
        Ok(Self {
            core: encode::stream::StreamEncoder::new(config),
        })
    }

    /// Starts an independent stream with the same options, reusing allocations.
    ///
    /// This discards any unfinished input and queued output. To keep the
    /// previous stream, drain [`Self::finish`] until [`Status::Done`] first.
    /// Drop the encoder to release retained buffers, including the 32 MiB
    /// match table at quality 9. Reset does not securely erase memory.
    pub fn reset(&mut self) {
        self.core.reset();
    }

    /// Consumes uncompressed input and writes compressed bytes into `output`.
    ///
    /// Advance input by [`Progress::consumed`] and use only the first
    /// [`Progress::produced`] bytes of output. On [`Status::NeedOutput`],
    /// call again with the remaining input and fresh output space. The
    /// encoder drains queued bytes before accepting the next chunk.
    /// Call [`Self::finish`] only after all input has been consumed.
    ///
    /// After the first call to [`Self::finish`], `process` consumes no input
    /// and only drains queued bytes. It returns [`Status::Done`] when
    /// no output remains.
    ///
    /// ```
    /// use brutli::{Encoder, Status};
    ///
    /// let source = b"one message, small output buffer";
    /// let mut remaining = source.as_slice();
    /// let mut encoder = Encoder::new();
    /// let mut encoded = Vec::new();
    /// let mut buffer = [0; 8];
    /// loop {
    ///     let progress = if remaining.is_empty() {
    ///         encoder.finish(&mut buffer)
    ///     } else {
    ///         encoder.process(remaining, &mut buffer)
    ///     };
    ///     remaining = &remaining[progress.consumed..];
    ///     encoded.extend_from_slice(&buffer[..progress.produced]);
    ///     if progress.status == Status::Done {
    ///         break;
    ///     }
    /// }
    /// assert_eq!(brutli::decompress(&encoded, source.len())?, source);
    /// # Ok::<(), brutli::DecodeError>(())
    /// ```
    pub fn process(&mut self, input: &[u8], output: &mut [u8]) -> Progress {
        self.core.process(input, output)
    }

    /// Declares that no more input is available, flushes the remaining
    /// buffered input as final metablocks, terminates the stream, and drains
    /// output.
    ///
    /// If output fills first, call `finish` again with additional output
    /// space. No further input is accepted, even while output is pending.
    pub fn finish(&mut self, output: &mut [u8]) -> Progress {
        self.core.finish(output)
    }
}

impl Default for Encoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Errors reported while encoding a Brotli stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EncodeError {
    /// The requested quality is outside the Brotli range `0..=11`.
    InvalidQuality {
        /// The rejected quality value.
        quality: u8,
    },
    /// The requested `WBITS` value is outside the RFC 7932 range `10..=24`.
    InvalidWindowBits {
        /// The rejected `WBITS` value.
        window_bits: u8,
    },
}

impl fmt::Display for EncodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidQuality { quality } => {
                write!(formatter, "Brotli quality must be in 0..=11, got {quality}")
            }
            Self::InvalidWindowBits { window_bits } => write!(
                formatter,
                "RFC 7932 window bits must be in 10..=24, got {window_bits}"
            ),
        }
    }
}

impl std::error::Error for EncodeError {}

/// Encodes one RFC 7932 stream at quality 5 with `WBITS=22`.
///
/// Use [`compress_with_options`] to change the quality, window or mode.
#[must_use]
pub fn compress(input: &[u8]) -> Vec<u8> {
    encode::compress(input)
}

/// Encodes one complete Brotli stream with explicit encoder options.
///
/// Quality values `0..=11` and RFC 7932 window values `10..=24` are accepted.
/// For incremental encoding with these options, use [`Encoder::with_options`].
pub fn compress_with_options(
    input: &[u8],
    options: EncoderOptions,
) -> Result<Vec<u8>, EncodeError> {
    encode::compress_with_options(input, options)
}

/// Encodes one complete RFC 7932 Brotli stream with a selected window size.
///
/// `window_bits` must be in the RFC 7932 range `10..=24`. The maximum backward
/// distance is `(1 << window_bits) - 16` bytes. For incremental encoding, set
/// [`EncoderOptions::window_bits`] and use [`Encoder::with_options`].
pub fn compress_with_window_bits(input: &[u8], window_bits: u8) -> Result<Vec<u8>, EncodeError> {
    compress_with_options(
        input,
        EncoderOptions {
            window_bits,
            ..EncoderOptions::default()
        },
    )
}

/// Encodes one complete Brotli stream using a selected quality level and the
/// default `WBITS=22` window.
///
/// Accepts qualities `0..=11`. Qualities 5–9 share a greedy parser. Qualities
/// 10 and 11 spend more time and memory searching for cheaper command sequences.
/// For incremental encoding, set [`EncoderOptions::quality`] and use
/// [`Encoder::with_options`].
pub fn compress_with_quality(input: &[u8], quality: u8) -> Result<Vec<u8>, EncodeError> {
    compress_with_options(
        input,
        EncoderOptions {
            quality,
            ..EncoderOptions::default()
        },
    )
}

/// Decompresses one complete Brotli stream into a `Vec<u8>`.
///
/// The helper is strict: trailing bytes after the first Brotli stream are
/// rejected, and decoded output is capped at `max_output_size`.
pub fn decompress(input: &[u8], max_output_size: usize) -> Result<Vec<u8>, DecodeError> {
    decompress_with_limits(
        input,
        DecoderLimits {
            max_output_size,
            max_window_bits: decode::RFC7932_MAX_WINDOW_BITS,
        },
    )
}

/// Decompresses exactly one stream with explicit output and window limits.
///
/// Like [`decompress`], this rejects trailing data. For framed streams use
/// [`Decoder::with_limits`] to keep the unconsumed bytes.
///
/// ```
/// use brutli::{DecoderLimits, compress, decompress_with_limits};
///
/// let limits = DecoderLimits { max_output_size: 1024, max_window_bits: 22 };
/// let decoded = decompress_with_limits(&compress(b"example"), limits)?;
/// assert_eq!(decoded, b"example");
/// # Ok::<(), brutli::DecodeError>(())
/// ```
pub fn decompress_with_limits(input: &[u8], limits: DecoderLimits) -> Result<Vec<u8>, DecodeError> {
    let mut decoder = Decoder::with_limits(limits);
    let mut input_offset = 0;
    let mut output = Vec::new();
    let mut finishing = false;

    loop {
        let mut buffer = [0_u8; 8192];
        let progress = if finishing {
            decoder.finish(&mut buffer)?
        } else {
            decoder.process(&input[input_offset..], &mut buffer)?
        };

        if !finishing {
            input_offset = input_offset
                .checked_add(progress.consumed)
                .ok_or(DecodeError::OutputSizeOverflow)?;
            if input_offset > input.len() {
                return Err(DecodeError::InvalidCompressedData);
            }
        }
        output.extend_from_slice(&buffer[..progress.produced]);

        match progress.status {
            Status::NeedOutput => {}
            Status::NeedInput => {
                if input_offset != input.len() {
                    return Err(DecodeError::InvalidCompressedData);
                }
                finishing = true;
            }
            Status::Done => {
                let remaining = input.len() - input_offset;
                if remaining != 0 {
                    return Err(DecodeError::TrailingData { remaining });
                }
                return Ok(output);
            }
        }
    }
}

fn map_core_error(error: decode::CoreError) -> DecodeError {
    match error {
        decode::CoreError::InvalidStreamHeader => DecodeError::InvalidStreamHeader,
        decode::CoreError::InvalidMetaBlock => DecodeError::InvalidMetaBlock,
        decode::CoreError::InvalidCompressedData => DecodeError::InvalidCompressedData,
        decode::CoreError::NonZeroPadding => DecodeError::NonZeroPadding,
        decode::CoreError::WindowLimitExceeded {
            window_bits,
            max_window_bits,
        } => DecodeError::WindowLimitExceeded {
            window_bits,
            max_window_bits,
        },
    }
}

/// Drives the internal decoder with bounded resources for coverage-guided fuzzing.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub fn fuzz_decode(input: &[u8]) {
    decode::fuzz_decode(input);
}
