use std::io::{self, BufRead, Read};

use crate::{DecodeError, DecodeStatus, Decoder};

/// A [`Read`] adapter that decodes one Brotli stream from a buffered reader.
///
/// `DecoderReader` consumes only bytes belonging to the first Brotli stream.
/// Any bytes already buffered after the stream remain available from the
/// underlying [`BufRead`] value returned by [`Self::into_inner`]. Decode errors
/// are terminal: subsequent non-empty reads return the same decode error
/// without accessing the underlying reader. Source I/O errors may be retried.
#[derive(Debug)]
pub struct DecoderReader<R> {
    inner: R,
    decoder: Decoder,
    status: DecodeStatus,
}

impl<R> DecoderReader<R> {
    /// Creates a reader with a default decoder.
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            decoder: Decoder::new(),
            status: DecodeStatus::NeedInput,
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
            status: DecodeStatus::NeedOutput,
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
        if output.is_empty() || self.status == DecodeStatus::Done {
            return Ok(0);
        }
        if let Some(error) = self.decoder.error {
            return Err(decode_error_to_io(error));
        }

        loop {
            // A pending copy can complete the stream without another byte.
            // Calling fill_buf first could block on an open connection.
            let draining = self.status == DecodeStatus::NeedOutput;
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
                DecodeStatus::Done => return Ok(0),
                DecodeStatus::NeedInput => {
                    if !draining && progress.consumed == 0 {
                        return Err(io::Error::other(
                            "Brotli decoder made no progress while requesting input",
                        ));
                    }
                }
                DecodeStatus::NeedOutput => {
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
