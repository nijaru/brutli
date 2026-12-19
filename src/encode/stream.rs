use super::bit_writer::BitWriter;
use super::distance::RecentDistances;
use super::fragment;
use super::greedy::emit_chunk;
use super::match_finder::MatchFinder;
use super::{
    EncoderConfig, MAX_META_BLOCK_SIZE, compress_with_config, write_final_empty_metablock,
    write_window_bits,
};
use crate::{Progress, Status};

#[derive(Debug)]
enum Matcher {
    Fragment(RecentDistances),
    Greedy(MatchFinder),
}

impl Matcher {
    fn finder(&mut self) -> Option<&mut MatchFinder> {
        match self {
            Self::Fragment(_) => None,
            Self::Greedy(finder) => Some(finder),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Buffering,
    Streaming,
    Finished,
}

/// Incremental encoder. Match history spans metablocks at qualities 2–11.
/// Qualities 0 and 1 reset the hash table for each fragment but still carry
/// the decoder's recent distances across fragment boundaries.
#[derive(Debug)]
pub(crate) struct StreamEncoder {
    config: EncoderConfig,
    matcher: Matcher,
    writer: BitWriter,
    window: Vec<u8>,
    /// Window-relative frontier of emitted input; equals the parse frontier.
    flushed: usize,
    phase: Phase,
}

impl StreamEncoder {
    pub(crate) fn new(config: EncoderConfig) -> Self {
        let matcher = if config.quality() <= 1 {
            Matcher::Fragment(RecentDistances::default())
        } else {
            Matcher::Greedy(MatchFinder::new(config))
        };
        Self {
            config,
            matcher,
            writer: BitWriter::default(),
            window: Vec::new(),
            flushed: 0,
            phase: Phase::Buffering,
        }
    }

    pub(crate) fn reset(&mut self) {
        match &mut self.matcher {
            Matcher::Fragment(ring) => *ring = RecentDistances::default(),
            Matcher::Greedy(finder) => finder.reset(),
        }
        self.writer.reset();
        self.window.clear();
        self.flushed = 0;
        self.phase = Phase::Buffering;
    }

    fn chunk_cap(&self) -> usize {
        if self.config.quality() <= 1 {
            1_usize << self.config.window_bits()
        } else {
            MAX_META_BLOCK_SIZE
        }
    }

    /// Grow geometrically, but never past the largest window needed for one
    /// chunk plus retained history. Plain Vec doubling would double the chunk
    /// cap to 32 MiB before the first emission and keep that capacity around.
    fn reserve_window(&mut self, additional: usize) {
        let required = self.window.len() + additional;
        if required <= self.window.capacity() {
            return;
        }
        let history = if self.config.quality() <= 1 {
            0
        } else {
            self.config.max_backward_distance()
        };
        let max_capacity = self.chunk_cap() + history + 2;
        let mut target = self.window.capacity().saturating_mul(2).max(required);
        target = target.min(max_capacity).max(required);
        self.window.reserve_exact(target - self.window.len());
    }

    /// Drain each encoded chunk before accepting input for the next one.
    pub(crate) fn process(&mut self, input: &[u8], output: &mut [u8]) -> Progress {
        let mut consumed = 0;
        let mut produced = 0;
        loop {
            let progress = self.drain(&mut output[produced..]);
            produced += progress.produced;
            if progress.status != Status::NeedInput || consumed == input.len() {
                return Progress {
                    consumed,
                    produced,
                    status: progress.status,
                };
            }

            let remaining = &input[consumed..];
            let pending = self.window.len() - self.flushed;
            // Fill to one byte past the chunk cap before emitting. A stream
            // that ends at or below the cap therefore reaches `finish` with
            // nothing emitted and keeps its exact one-shot form (including a
            // single last metablock instead of a non-last one plus a
            // terminating empty metablock).
            let fill = (self.chunk_cap() + 1 - pending).min(remaining.len());
            self.reserve_window(fill);
            self.window.extend_from_slice(&remaining[..fill]);
            consumed += fill;

            if self.window.len() - self.flushed > self.chunk_cap() {
                self.emit(false);
            }
        }
    }

    /// Emits the remaining input as final chunks, terminates the stream,
    /// and drains completed output bytes into `output`. Idempotent: further
    /// calls only drain.
    pub(crate) fn finish(&mut self, output: &mut [u8]) -> Progress {
        match self.phase {
            Phase::Finished => return self.drain(output),
            Phase::Buffering => {
                // No header written yet: preserve the one-shot representation.
                let stream = compress_with_config(&self.window, self.config, self.matcher.finder());
                self.writer = BitWriter::from_bytes(stream);
            }
            Phase::Streaming => {
                // process emits only after seeing one byte of the next chunk.
                let pending = self.window.len() - self.flushed;
                debug_assert!((1..=self.chunk_cap()).contains(&pending));
                self.emit(true);
                self.writer.align_to_byte();
            }
        }
        self.window.clear();
        self.flushed = 0;
        self.phase = Phase::Finished;
        self.drain(output)
    }

    fn emit(&mut self, is_last: bool) {
        debug_assert!(self.window.len() > self.flushed);
        if self.phase == Phase::Buffering {
            write_window_bits(&mut self.writer, self.config.window_bits());
            self.phase = Phase::Streaming;
        }

        let chunk_start = self.flushed;
        let chunk_cap = self.chunk_cap();
        match &mut self.matcher {
            Matcher::Greedy(finder) => {
                let end = emit_chunk(
                    &self.window,
                    chunk_start,
                    finder,
                    &mut self.writer,
                    self.config,
                    is_last,
                );
                // Only a subsequent chunk needs compacted match history.
                if is_last {
                    return;
                }
                let dropped = end.saturating_sub(self.config.max_backward_distance());
                if dropped != 0 {
                    self.window.drain(..dropped);
                    finder.compact(dropped);
                }
                self.flushed = end - dropped;
            }
            Matcher::Fragment(ring) => {
                // Fragments carry recent distances but never search older input.
                debug_assert_eq!(chunk_start, 0);
                let end = chunk_cap.min(self.window.len());
                fragment::compress_fragment_range(
                    &self.window[..end],
                    &mut self.writer,
                    self.config,
                    ring,
                );
                if is_last {
                    // Fragment blocks are always non-final on the wire.
                    write_final_empty_metablock(&mut self.writer);
                } else {
                    self.window.drain(..end);
                }
            }
        }
    }

    /// Copies queued output bytes into `output` and reports what the caller
    /// must supply next.
    fn drain(&mut self, output: &mut [u8]) -> Progress {
        let produced = self.writer.drain_bytes(output);
        let status = if self.writer.queued_bytes() > 0 {
            Status::NeedOutput
        } else if self.phase == Phase::Finished {
            Status::Done
        } else {
            Status::NeedInput
        };
        Progress {
            consumed: 0,
            produced,
            status,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{DEFAULT_WINDOW_BITS, EncoderConfig, MAX_META_BLOCK_SIZE};
    use super::StreamEncoder;
    use crate::{EncoderOptions, Status, decompress};

    fn default_config() -> EncoderConfig {
        EncoderConfig::new(DEFAULT_WINDOW_BITS, 5, crate::EncoderMode::Generic).unwrap()
    }

    fn drive_to_completion(encoder: &mut StreamEncoder, output: &mut Vec<u8>) -> Status {
        let mut chunk = [0_u8; 4096];
        loop {
            let progress = encoder.finish(&mut chunk);
            output.extend_from_slice(&chunk[..progress.produced]);
            match progress.status {
                Status::Done => return Status::Done,
                Status::NeedOutput => continue,
                Status::NeedInput => unreachable!("finish never requests input"),
            }
        }
    }

    fn encode_incrementally(input: &[u8], chunk_size: usize, config: EncoderConfig) -> Vec<u8> {
        let mut encoder = StreamEncoder::new(config);
        let mut output = Vec::new();
        let mut buffer = [0_u8; 8192];

        for chunk in input.chunks(chunk_size) {
            let mut consumed = 0_usize;
            loop {
                let progress = encoder.process(&chunk[consumed..], &mut buffer);
                consumed += progress.consumed;
                output.extend_from_slice(&buffer[..progress.produced]);
                match progress.status {
                    Status::NeedOutput => continue,
                    Status::NeedInput => break,
                    Status::Done => unreachable!("process never terminates the stream"),
                }
            }
            debug_assert_eq!(consumed, chunk.len());
        }

        drive_to_completion(&mut encoder, &mut output);
        output
    }

    #[test]
    fn small_input_matches_one_shot_exactly() {
        let source = b"the quick brown fox jumps over the lazy dog. ".repeat(96);
        for chunk_size in [1, 7, 1024, 4096, source.len()] {
            let streamed = encode_incrementally(&source, chunk_size, default_config());
            assert_eq!(streamed, crate::encode::compress(&source));
        }
    }

    #[test]
    fn multi_metablock_stream_matches_one_shot_exactly() {
        let unit = b"the quick brown fox jumps over the lazy dog. ".repeat(96);
        let mut source = unit.repeat((MAX_META_BLOCK_SIZE / unit.len()) + 2);
        source.truncate(MAX_META_BLOCK_SIZE + 4096);

        let streamed = encode_incrementally(&source, 1 << 20, default_config());
        let one_shot = crate::encode::compress(&source);
        assert_eq!(streamed, one_shot);
        assert_eq!(decompress(&streamed, source.len()).unwrap(), source);
    }

    #[test]
    fn finish_keeps_the_lookahead_byte_with_output_still_queued() {
        for quality in [0, 1, 5] {
            let config = EncoderConfig::new(10, quality, crate::EncoderMode::Generic).unwrap();
            let mut encoder = StreamEncoder::new(config);
            let mut source = vec![b'a'; encoder.chunk_cap()];
            source.push(b'b');
            let progress = encoder.process(&source, &mut []);
            assert_eq!(progress.consumed, source.len());
            assert_eq!(progress.status, Status::NeedOutput);
            assert_eq!(encoder.finish(&mut []).status, Status::NeedOutput);
            let mut output = Vec::new();
            drive_to_completion(&mut encoder, &mut output);
            assert_eq!(decompress(&output, source.len()).unwrap(), source);
        }
    }

    #[test]
    fn reset_after_compaction_discards_history_and_partial_bits() {
        let config = EncoderConfig::new(10, 5, crate::EncoderMode::Generic).unwrap();
        let source = b"alpha beta gamma delta epsilon zeta eta theta. ".repeat(100);
        let mut encoder = StreamEncoder::new(config);
        assert_eq!(encoder.process(&source, &mut []).consumed, source.len());
        // Force a non-final chunk without allocating a full 16 MiB metablock.
        encoder.emit(false);
        assert_eq!(encoder.flushed, config.max_backward_distance());
        assert_eq!(encoder.window.len(), encoder.flushed);
        assert!(encoder.writer.queued_bytes() > 0);

        encoder.reset();
        let next = &source[13..700];
        assert_eq!(encoder.process(next, &mut []).consumed, next.len());
        let mut output = Vec::new();
        drive_to_completion(&mut encoder, &mut output);
        assert_eq!(output, encode_incrementally(next, 13, config));
    }

    #[test]
    fn small_window_round_trips() {
        let config = EncoderConfig::new(10, 5, crate::EncoderMode::Generic).unwrap();
        let source = b"alpha beta gamma delta epsilon zeta eta theta. ".repeat(200);

        let streamed = encode_incrementally(&source, 333, config);
        assert_eq!(decompress(&streamed, source.len()).unwrap(), source);

        let mut decoded = vec![0_u8; source.len() + 1];
        let info = brotli_decompressor::brotli_decode(&streamed, &mut decoded);
        assert!(matches!(
            info.result,
            brotli_decompressor::BrotliResult::ResultSuccess
        ));
        assert_eq!(info.decoded_size, source.len());
        assert_eq!(&decoded[..info.decoded_size], &source[..]);
    }

    #[test]
    fn quality_zero_stream_matches_one_shot() {
        let mut source = vec![0_u8; MAX_META_BLOCK_SIZE + 64];
        for (index, chunk) in source.as_chunks_mut::<8>().0.iter_mut().enumerate() {
            chunk.copy_from_slice(&(index as u64).to_le_bytes());
        }

        let one_shot = crate::encode::compress_with_options(
            &source,
            EncoderOptions {
                quality: 0,
                ..EncoderOptions::default()
            },
        )
        .unwrap();
        // Streaming q0 fragments must match the one-shot fragment output
        // (independent fragments, ring threaded across them).
        let config =
            EncoderConfig::new(DEFAULT_WINDOW_BITS, 0, crate::EncoderMode::Generic).unwrap();
        let streamed_q0 = encode_incrementally(&source, 1 << 20, config);
        assert_eq!(streamed_q0, one_shot);
        assert_eq!(decompress(&streamed_q0, source.len()).unwrap(), source);
    }

    #[test]
    fn quality_one_stream_matches_one_shot() {
        let unit = b"the quick brown fox jumps over the lazy dog. ".repeat(96);
        let mut source = unit.repeat((MAX_META_BLOCK_SIZE / unit.len()) + 2);
        source.truncate(MAX_META_BLOCK_SIZE + 4096);

        let one_shot = crate::encode::compress_with_options(
            &source,
            EncoderOptions {
                quality: 1,
                ..EncoderOptions::default()
            },
        )
        .unwrap();
        let config =
            EncoderConfig::new(DEFAULT_WINDOW_BITS, 1, crate::EncoderMode::Generic).unwrap();
        let streamed_q1 = encode_incrementally(&source, 1 << 20, config);
        assert_eq!(streamed_q1, one_shot);
        assert_eq!(decompress(&streamed_q1, source.len()).unwrap(), source);
    }

    #[test]
    fn fragment_stream_multi_fragment_matches_one_shot() {
        // WBITS 10 gives 1 KiB fragments: this stream spans many fragments,
        // each compressed independently with the ring threaded across them.
        let config = EncoderConfig::new(10, 1, crate::EncoderMode::Generic).unwrap();
        let source = b"alpha beta gamma delta epsilon zeta eta theta. ".repeat(300);

        let streamed = encode_incrementally(&source, 333, config);
        assert_eq!(
            streamed,
            crate::encode::compress_with_options(
                &source,
                EncoderOptions {
                    quality: 1,
                    window_bits: 10,
                    ..EncoderOptions::default()
                },
            )
            .unwrap()
        );
        assert_eq!(decompress(&streamed, source.len()).unwrap(), source);

        let mut decoded = vec![0_u8; source.len() + 1];
        let info = brotli_decompressor::brotli_decode(&streamed, &mut decoded);
        assert!(matches!(
            info.result,
            brotli_decompressor::BrotliResult::ResultSuccess
        ));
        assert_eq!(info.decoded_size, source.len());
        assert_eq!(&decoded[..info.decoded_size], &source[..]);
    }

    #[test]
    fn streaming_window_capacity_is_bounded() {
        let config = EncoderConfig::new(10, 1, crate::EncoderMode::Generic).unwrap();
        let mut encoder = StreamEncoder::new(config);
        let source = vec![0x5a_u8; 4096];
        let mut output = Vec::new();
        let mut buffer = [0_u8; 128];
        let mut consumed = 0_usize;
        while consumed < source.len() {
            let progress = encoder.process(&source[consumed..], &mut buffer);
            consumed += progress.consumed;
            output.extend_from_slice(&buffer[..progress.produced]);
        }
        loop {
            let progress = encoder.finish(&mut buffer);
            output.extend_from_slice(&buffer[..progress.produced]);
            if matches!(progress.status, Status::Done) {
                break;
            }
        }
        assert!(encoder.window.capacity() <= (1 << 10) + 2);
        assert_eq!(decompress(&output, source.len()).unwrap(), source);
    }

    #[test]
    fn empty_stream_matches_one_shot() {
        let mut encoder = StreamEncoder::new(default_config());
        let mut output = Vec::new();
        drive_to_completion(&mut encoder, &mut output);
        assert_eq!(output, crate::encode::compress(&[]));
    }

    #[test]
    fn finish_is_idempotent_and_rejects_late_input() {
        let mut encoder = StreamEncoder::new(default_config());
        let mut output = Vec::new();
        let status = drive_to_completion(&mut encoder, &mut output);
        assert_eq!(status, Status::Done);

        // Late input is not consumed; the encoder keeps reporting Done.
        let mut buffer = [0_u8; 16];
        let progress = encoder.process(b"late bytes", &mut buffer);
        assert_eq!(progress.consumed, 0);
        assert_eq!(progress.status, Status::Done);
        let again = encoder.finish(&mut buffer);
        assert_eq!(again.status, Status::Done);
    }

    #[test]
    fn random_input_still_round_trips() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut source = vec![0_u8; 1 << 16];
        for chunk in source.as_chunks_mut::<8>().0 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            chunk.copy_from_slice(&state.to_le_bytes());
        }

        let streamed = encode_incrementally(&source, 1000, default_config());
        assert_eq!(decompress(&streamed, source.len()).unwrap(), source);
    }
}
