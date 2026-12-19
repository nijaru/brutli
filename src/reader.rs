use std::io::{self, BufRead, Read};

use crate::{DecodeError, Decoder, DecoderLimits, Status};

/// A [`Read`] adapter that decodes one Brotli stream from a buffered reader.
///
/// `DecoderReader` consumes only bytes belonging to the first Brotli stream.
/// Any bytes already buffered after the stream remain available from the
/// underlying [`BufRead`] value returned by [`Self::into_inner`]. Decode errors
/// are terminal: subsequent non-empty reads return the same decode error
/// without accessing the underlying reader. Source I/O errors may be retried.
///
/// # Reading a length-delimited message
///
/// If a protocol specifies the compressed length, check it before decoding.
/// [`Read::take`] prevents the decoder from consuming the next message. Check
/// the remaining allowance too: this adapter stops at the first stream, even
/// if the declared frame is longer. On error, don't assume the reader is at
/// the next frame boundary.
///
/// ```
/// use std::io::{self, BufRead, Read};
/// use brutli::{DecoderLimits, DecoderReader};
///
/// fn read_frame(input: &mut impl BufRead, length: u64) -> io::Result<Vec<u8>> {
///     if length > 4 * 1024 * 1024 {
///         return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
///     }
///     let limits = DecoderLimits {
///         max_output_size: 16 * 1024 * 1024,
///         max_window_bits: 22,
///     };
///     let mut reader = DecoderReader::with_limits(input.take(length), limits);
///     let mut message = Vec::new();
///     reader.read_to_end(&mut message)?;
///     if reader.into_inner().limit() != 0 {
///         return Err(io::Error::new(io::ErrorKind::InvalidData, "frame length mismatch"));
///     }
///     Ok(message)
/// }
///
/// let mut wire = brutli::compress(b"first message");
/// let length = wire.len() as u64;
/// wire.extend_from_slice(b"next frame");
/// let mut input = wire.as_slice();
/// assert_eq!(read_frame(&mut input, length)?, b"first message");
/// assert_eq!(input, b"next frame");
/// # assert!(read_frame(&mut wire.as_slice(), length - 1).is_err());
/// # assert!(read_frame(&mut wire.as_slice(), length + 1).is_err());
/// # let mut untouched = wire.as_slice();
/// # assert!(read_frame(&mut untouched, u64::MAX).is_err());
/// # assert_eq!(untouched, wire.as_slice());
/// # Ok::<(), io::Error>(())
/// ```
#[derive(Debug)]
pub struct DecoderReader<R> {
    inner: R,
    decoder: Decoder,
    status: Status,
}

impl<R> DecoderReader<R> {
    /// Creates a reader with a default decoder.
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            decoder: Decoder::new(),
            status: Status::NeedInput,
        }
    }

    /// Creates a reader with the same resource limits as [`Decoder::with_limits`].
    pub fn with_limits(inner: R, limits: DecoderLimits) -> Self {
        Self {
            inner,
            decoder: Decoder::with_limits(limits),
            status: Status::NeedInput,
        }
    }

    /// Creates a reader using a caller-configured decoder.
    ///
    /// This is useful for applying limits such as [`Decoder::with_output_limit`].
    /// If the decoder has already processed input, start `inner` at the first
    /// unconsumed byte. Pending output is drained before reading from `inner`.
    pub fn with_decoder(inner: R, decoder: Decoder) -> Self {
        Self {
            inner,
            decoder,
            status: Status::NeedOutput,
        }
    }

    /// Returns a shared reference to the underlying reader.
    pub fn get_ref(&self) -> &R {
        &self.inner
    }

    /// Returns a mutable reference to the underlying reader.
    pub fn get_mut(&mut self) -> &mut R {
        &mut self.inner
    }

    /// Returns a shared reference to the decoder.
    pub fn decoder(&self) -> &Decoder {
        &self.decoder
    }

    /// Consumes the adapter and returns the underlying reader.
    pub fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: BufRead> Read for DecoderReader<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() || self.status == Status::Done {
            return Ok(0);
        }
        if let Some(error) = self.decoder.error {
            return Err(decode_error_to_io(error));
        }

        loop {
            // A pending copy can complete the stream without another byte.
            // Calling fill_buf first could block on an open connection.
            let draining = self.status == Status::NeedOutput;
            let progress = if draining {
                self.decoder.process(&[], output)
            } else {
                let input = self.inner.fill_buf()?;
                if input.is_empty() {
                    self.decoder.finish(output)
                } else {
                    self.decoder.process(input, output)
                }
            }
            .map_err(decode_error_to_io)?;
            if progress.consumed != 0 {
                self.inner.consume(progress.consumed);
            }
            self.status = progress.status;

            if progress.produced != 0 {
                return Ok(progress.produced);
            }

            match progress.status {
                Status::Done => return Ok(0),
                Status::NeedInput => {
                    if !draining && progress.consumed == 0 {
                        return Err(io::Error::other(
                            "Brotli decoder made no progress while requesting input",
                        ));
                    }
                }
                Status::NeedOutput => {
                    return Err(io::Error::other(
                        "Brotli decoder made no progress with non-empty output buffer",
                    ));
                }
            }
        }
    }
}

fn decode_error_to_io(error: DecodeError) -> io::Error {
    let kind = match error {
        DecodeError::UnexpectedEof => io::ErrorKind::UnexpectedEof,
        _ => io::ErrorKind::InvalidData,
    };
    io::Error::new(kind, error)
}
