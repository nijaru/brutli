use brutli::{
    DecodeError, Decoder, EncodeError, EncoderOptions, compress, compress_with_options,
    compress_with_window_bits, decompress,
};

#[test]
fn default_compression_uses_window_22() {
    let encoded = compress(b"Brotli data");
    let mut decoder = Decoder::with_max_window_bits(21);
    let mut output = [0_u8; 32];

    assert_eq!(
        decoder.process(&encoded, &mut output),
        Err(DecodeError::WindowLimitExceeded {
            window_bits: 22,
            max_window_bits: 21,
        })
    );
}

#[test]
fn compression_accepts_all_rfc_window_sizes() {
    let source = b"abcd".repeat(4096);

    for window_bits in 10..=24 {
        let encoded = compress_with_window_bits(&source, window_bits).unwrap();
        assert_eq!(decompress(&encoded, source.len()).unwrap(), source);
    }
}

#[test]
fn compression_accepts_explicit_options() {
    let source = b"abcd".repeat(1024);
    for mode in [
        brutli::EncoderMode::Generic,
        brutli::EncoderMode::Text,
        brutli::EncoderMode::Font,
    ] {
        let encoded = compress_with_options(
            &source,
            EncoderOptions {
                quality: 1,
                window_bits: 10,
                mode,
            },
        )
        .unwrap();

        assert_eq!(decompress(&encoded, source.len()).unwrap(), source);
    }
}

#[test]
fn compression_accepts_all_quality_levels() {
    let source = b"abcd".repeat(4096);

    for quality in 0..=11 {
        let encoded = brutli::compress_with_quality(&source, quality).unwrap();
        assert_eq!(decompress(&encoded, source.len()).unwrap(), source);
    }
}

#[test]
fn adaptive_contexts_distinguish_two_and_three_byte_utf8_leads() {
    // Mix binary triples with lead bytes on both sides of the 0xe0 cutoff.
    // Self-decoding would miss a shared error in the context table.
    let mut source = Vec::new();
    let mut state = 37u32;
    for _ in 0..4096 {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let lead = match state & 3 {
            1 => 0xe1,
            3 => 0xd1,
            _ => 0xc2,
        } + ((state >> 1) % 14) as u8;
        let middle = 0x80 | ((state >> 8) as u8 & 63);
        let last = if state & 1 != 0 {
            0x80 | ((state >> 16) as u8 & 63)
        } else {
            b'a' + ((state >> 16) % 26) as u8
        };
        source.extend_from_slice(&[lead, middle, last]);
        if state & 31 == 0 {
            source.extend_from_slice(b"repeated text to interleave copies and literals");
        }
    }
    for quality in [10, 11] {
        let encoded = brutli::compress_with_quality(&source, quality).unwrap();
        let mut decoded = vec![0; source.len() + 1];
        let info = brotli_decompressor::brotli_decode(&encoded, &mut decoded);
        assert!(matches!(
            info.result,
            brotli_decompressor::BrotliResult::ResultSuccess
        ));
        assert_eq!(&decoded[..info.decoded_size], source);
    }
}

#[test]
fn high_quality_parsing_beats_greedy_on_mixed_text() {
    let mut source = Vec::new();
    for i in 0..300 {
        source.extend_from_slice(
            format!(
                "The number of items in section {} is {}. See section {} for details.\n",
                i % 59,
                i % 37,
                i % 41
            )
            .as_bytes(),
        );
    }
    let greedy = compress(&source);
    let q10 = brutli::compress_with_quality(&source, 10).unwrap();
    let q11 = brutli::compress_with_quality(&source, 11).unwrap();
    assert!(
        q10.len() < greedy.len(),
        "{} vs {}",
        q10.len(),
        greedy.len()
    );
    assert!(q11.len() <= q10.len());
    for encoded in [q10, q11] {
        let mut decoded = vec![0; source.len() + 1];
        let info = brotli_decompressor::brotli_decode(&encoded, &mut decoded);
        assert!(matches!(
            info.result,
            brotli_decompressor::BrotliResult::ResultSuccess
        ));
        assert_eq!(&decoded[..info.decoded_size], source);
    }
}

#[test]
fn font_mode_round_trips_with_match_distances() {
    // Font input that takes the greedy path: repeated glyphs far enough apart
    // to be encoded as backward references rather than a periodic block.
    let mut source = Vec::new();
    for _ in 0..256 {
        source.extend_from_slice(b"\x00glyph run with binary\xff payload\x01 ");
    }
    assert!(source.len() > 4096);

    for quality in [4, 5, 11] {
        let encoded = compress_with_options(
            &source,
            EncoderOptions {
                quality,
                window_bits: 22,
                mode: brutli::EncoderMode::Font,
            },
        )
        .unwrap();
        assert!(encoded.len() < source.len());
        assert_eq!(decompress(&encoded, source.len()).unwrap(), source);
    }
}

#[test]
fn compression_rejects_invalid_quality_levels() {
    for quality in [12, u8::MAX] {
        assert_eq!(
            brutli::compress_with_quality(b"Brotli data", quality),
            Err(EncodeError::InvalidQuality { quality })
        );
    }
}

#[test]
fn compression_rejects_invalid_window_sizes() {
    for window_bits in [0, 9, 25, u8::MAX] {
        assert_eq!(
            compress_with_window_bits(b"Brotli data", window_bits),
            Err(EncodeError::InvalidWindowBits { window_bits })
        );
    }
}

#[test]
fn large_input_compresses_across_multiple_metablocks() {
    // Repeating text above the 16 MiB single-metablock cap: at least two
    // metablocks, each individually compressed, round-tripping through both
    // Brutli and the reference decoder.
    let unit = b"the quick brown fox jumps over the lazy dog. ".repeat(96);
    let mut source = unit.repeat(((1_usize << 24) / unit.len()) + 2);
    source.truncate((1_usize << 24) + 4096);

    let encoded = brutli::compress(&source);
    assert!(encoded.len() < source.len() / 8);
    assert_eq!(decompress(&encoded, source.len()).unwrap(), source);

    let mut decoded = vec![0_u8; source.len() + 1];
    let info = brotli_decompressor::brotli_decode(&encoded, &mut decoded);
    assert!(matches!(
        info.result,
        brotli_decompressor::BrotliResult::ResultSuccess
    ));
    assert_eq!(info.decoded_size, source.len());
    assert_eq!(&decoded[..info.decoded_size], &source[..]);
}

#[test]
fn large_random_input_falls_back_to_stored_metablocks() {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut source = vec![0_u8; (1_usize << 24) + 64];
    for chunk in source.as_chunks_mut::<8>().0 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        chunk.copy_from_slice(&state.to_le_bytes());
    }

    let encoded = brutli::compress(&source);
    assert_eq!(decompress(&encoded, source.len()).unwrap(), source);

    let mut decoded = vec![0_u8; source.len() + 1];
    let info = brotli_decompressor::brotli_decode(&encoded, &mut decoded);
    assert!(matches!(
        info.result,
        brotli_decompressor::BrotliResult::ResultSuccess
    ));
    assert_eq!(info.decoded_size, source.len());
    assert_eq!(&decoded[..info.decoded_size], &source[..]);
}

#[test]
fn incremental_encoder_matches_one_shot_output() {
    let source = b"the quick brown fox jumps over the lazy dog. ".repeat(96);

    // Byte-identical output regardless of feed granularity, including the
    // trivially small buffer sizes that exercise the drain loop.
    for chunk_size in [1, 3, 17, 1024, source.len()] {
        let mut encoder = brutli::Encoder::new();
        let mut output = Vec::new();
        let mut buffer = [0_u8; 16];

        for chunk in source.chunks(chunk_size) {
            let mut consumed = 0_usize;
            loop {
                let progress = encoder.process(&chunk[consumed..], &mut buffer);
                consumed += progress.consumed;
                output.extend_from_slice(&buffer[..progress.produced]);
                match progress.status {
                    brutli::Status::NeedOutput => continue,
                    brutli::Status::NeedInput => break,
                    brutli::Status::Done => panic!("process must not finish the stream"),
                }
            }
            assert_eq!(consumed, chunk.len());
        }

        loop {
            let progress = encoder.finish(&mut buffer);
            output.extend_from_slice(&buffer[..progress.produced]);
            match progress.status {
                brutli::Status::Done => break,
                brutli::Status::NeedOutput => continue,
                brutli::Status::NeedInput => unreachable!("finish needs no input"),
            }
        }

        assert_eq!(output, brutli::compress(&source));
        assert_eq!(decompress(&output, source.len()).unwrap(), source);
    }
}

#[test]
fn incremental_encoder_drains_large_streams_incrementally() {
    let unit = b"the quick brown fox jumps over the lazy dog. ".repeat(96);
    let mut source = unit.repeat((16_usize << 20) / unit.len() + 2);
    source.truncate((16_usize << 20) + 4096);

    let mut encoder = brutli::Encoder::new();
    let mut output = Vec::new();
    let mut buffer = [0_u8; 4096];
    let mut feed = 0_usize;

    while feed < source.len() {
        let progress = encoder.process(&source[feed..], &mut buffer);
        feed += progress.consumed;
        output.extend_from_slice(&buffer[..progress.produced]);
    }
    loop {
        let progress = encoder.finish(&mut buffer);
        output.extend_from_slice(&buffer[..progress.produced]);
        if matches!(progress.status, brutli::Status::Done) {
            break;
        }
    }

    assert_eq!(feed, source.len());
    // Multi-metablock output matches the one-shot multi-metablock encoder.
    assert_eq!(output, brutli::compress(&source));
    assert_eq!(decompress(&output, source.len()).unwrap(), source);
}

#[test]
fn encoder_stops_accepting_input_while_output_is_queued() {
    use brutli::{Encoder, EncoderOptions, Status};

    for quality in [0, 1] {
        let options = EncoderOptions {
            quality,
            window_bits: 10,
            ..Default::default()
        };
        let input = b"repeated input spanning many fragments".repeat(500);
        let mut encoder = Encoder::with_options(options).unwrap();
        let first = encoder.process(&input, &mut []);
        assert_eq!(first.status, Status::NeedOutput);
        assert!(first.consumed > 0 && first.consumed < input.len());
        let mut remaining = &input[first.consumed..];
        let stalled = encoder.process(remaining, &mut []);
        assert_eq!(stalled.status, Status::NeedOutput);
        assert_eq!((stalled.consumed, stalled.produced), (0, 0));

        let mut bytes = Vec::new();
        let mut buffer = [0; 7];
        while !remaining.is_empty() {
            let p = encoder.process(remaining, &mut buffer);
            assert!(p.consumed + p.produced > 0);
            remaining = &remaining[p.consumed..];
            bytes.extend_from_slice(&buffer[..p.produced]);
        }
        loop {
            let p = encoder.finish(&mut buffer);
            bytes.extend_from_slice(&buffer[..p.produced]);
            if p.status == Status::Done {
                break;
            }
            assert_eq!(p.produced, buffer.len());
        }
        assert_eq!(
            bytes,
            brutli::compress_with_options(&input, options).unwrap()
        );
    }
}

#[test]
fn process_after_finish_drains_before_reporting_done() {
    use brutli::{Encoder, Status};

    let input = b"a stream with more than one byte of output";
    let expected = brutli::compress(input);
    let mut encoder = Encoder::new();
    assert_eq!(encoder.process(input, &mut []).consumed, input.len());
    assert_eq!(encoder.finish(&mut []).status, Status::NeedOutput);

    for (index, &expected_byte) in expected.iter().enumerate() {
        let mut byte = [0];
        let progress = encoder.process(b"too late", &mut byte);
        assert_eq!(progress.consumed, 0);
        assert_eq!(progress.produced, 1);
        assert_eq!(byte[0], expected_byte);
        let last = index + 1 == expected.len();
        assert_eq!(
            progress.status,
            if last {
                Status::Done
            } else {
                Status::NeedOutput
            }
        );
    }
}

#[test]
fn reset_starts_independent_streams_and_discards_pending_output() {
    use brutli::{Encoder, Status};

    let first = b"the quick brown fox jumps over the lazy dog. ".repeat(100);
    let second = b"the quick blue fish swims past another fish. ".repeat(16);
    for quality in 0..=11 {
        let options = EncoderOptions {
            quality,
            window_bits: 10,
            ..Default::default()
        };
        let mut encoder = Encoder::with_options(options).unwrap();
        // Abandon a partially supplied stream, including queued fragments at q0/1.
        let _ = encoder.process(&first, &mut []);
        encoder.reset();
        assert_eq!(encoder.process(&second, &mut []).consumed, second.len());
        assert_eq!(encoder.finish(&mut [0]).status, Status::NeedOutput);

        for input in [second.as_slice(), &[], &first[..800], &second] {
            encoder.reset();
            let progress = encoder.process(input, &mut []);
            assert_eq!(progress.consumed, input.len());
            let mut encoded = Vec::new();
            loop {
                let mut buf = [0; 7];
                let step = encoder.finish(&mut buf);
                encoded.extend_from_slice(&buf[..step.produced]);
                if step.status == Status::Done {
                    break;
                }
                assert_eq!(step.status, Status::NeedOutput);
                assert_eq!(step.produced, buf.len());
            }
            assert_eq!(
                encoded,
                compress_with_options(input, options).unwrap(),
                "quality {quality}"
            );
        }
    }
}

#[test]
fn incremental_encoder_rejects_input_after_done() {
    let mut encoder = brutli::Encoder::new();
    let mut buffer = [0_u8; 32];
    loop {
        let progress = encoder.finish(&mut buffer);
        if matches!(progress.status, brutli::Status::Done) {
            break;
        }
    }

    let progress = encoder.process(b"too late", &mut buffer);
    assert_eq!(progress.consumed, 0);
    assert!(matches!(progress.status, brutli::Status::Done));
}

#[test]
fn incremental_encoder_accepts_explicit_options() {
    let source = b"alpha beta gamma delta epsilon zeta eta theta. ".repeat(64);

    let mut encoder = brutli::Encoder::with_options(brutli::EncoderOptions {
        quality: 9,
        window_bits: 16,
        mode: brutli::EncoderMode::Font,
    })
    .unwrap();

    let mut output = Vec::new();
    let mut buffer = [0_u8; 64];
    let mut consumed = 0_usize;
    loop {
        let progress = encoder.process(&source[consumed..], &mut buffer);
        consumed += progress.consumed;
        output.extend_from_slice(&buffer[..progress.produced]);
        if matches!(progress.status, brutli::Status::NeedInput) {
            break;
        }
    }
    loop {
        let progress = encoder.finish(&mut buffer);
        output.extend_from_slice(&buffer[..progress.produced]);
        if matches!(progress.status, brutli::Status::Done) {
            break;
        }
    }

    assert_eq!(
        output,
        brutli::compress_with_options(
            &source,
            brutli::EncoderOptions {
                quality: 9,
                window_bits: 16,
                mode: brutli::EncoderMode::Font,
            }
        )
        .unwrap()
    );
    assert_eq!(decompress(&output, source.len()).unwrap(), source);
}

#[test]
fn incremental_encoder_round_trips_literal_heavy_input() {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut source = vec![0_u8; 2704];
    for chunk in source.as_chunks_mut::<8>().0 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        chunk.copy_from_slice(&state.to_le_bytes());
    }
    // Plant a few distant matches so the parser emits commands while most
    // input still remains literal.
    for copy in 0..32 {
        let from = 17 + copy * 5;
        let to = 1500 + copy * 33;
        let bytes: [u8; 8] = source[from..from + 8].try_into().unwrap();
        source[to..to + 8].copy_from_slice(&bytes);
    }

    for quality in [10, 11] {
        let options = brutli::EncoderOptions {
            quality,
            window_bits: 22,
            mode: brutli::EncoderMode::Generic,
        };
        let encoded = brutli::compress_with_options(&source, options).unwrap();
        let mut encoder = brutli::Encoder::with_options(options).unwrap();
        let mut streamed = Vec::new();
        let mut buffer = [0_u8; 64];
        let mut consumed = 0_usize;
        while consumed < source.len() {
            let progress = encoder.process(&source[consumed..], &mut buffer);
            consumed += progress.consumed;
            streamed.extend_from_slice(&buffer[..progress.produced]);
        }
        loop {
            let progress = encoder.finish(&mut buffer);
            streamed.extend_from_slice(&buffer[..progress.produced]);
            if matches!(progress.status, brutli::Status::Done) {
                break;
            }
        }
        assert_eq!(streamed, encoded);
        assert_eq!(decompress(&encoded, source.len()).unwrap(), source);
        let mut decoded = vec![0; source.len() + 1];
        let info = brotli_decompressor::brotli_decode(&encoded, &mut decoded);
        assert!(matches!(
            info.result,
            brotli_decompressor::BrotliResult::ResultSuccess
        ));
        assert_eq!(&decoded[..info.decoded_size], source);
    }
}

#[test]
fn quality_two_templated_input_uses_fragment_candidate() {
    use std::fmt::Write as _;

    let mut source = String::new();
    for i in 0..300 {
        writeln!(
            source,
            "records.push({{id:{i}, group:'group-{}', value:{}, label:'generated-item-{i}'}});",
            i % 13,
            (i * 31) % 1000
        )
        .unwrap();
        writeln!(
            source,
            "if (records[{i}].value % 2 === 0) {{ records[{i}].label = records[{i}].label.toUpperCase(); }}"
        )
        .unwrap();
    }
    let source = source.into_bytes();
    let fragment = brutli::compress_with_quality(&source, 1).unwrap();
    let encoded = brutli::compress_with_quality(&source, 2).unwrap();
    assert!(encoded.len() <= fragment.len());
    assert!(encoded.len() < source.len() / 10);

    let options = brutli::EncoderOptions {
        quality: 2,
        window_bits: 22,
        mode: brutli::EncoderMode::Generic,
    };
    let mut encoder = brutli::Encoder::with_options(options).unwrap();
    let mut streamed = Vec::new();
    let mut buffer = [0_u8; 97];
    let mut consumed = 0_usize;
    while consumed < source.len() {
        let progress = encoder.process(&source[consumed..], &mut buffer);
        consumed += progress.consumed;
        streamed.extend_from_slice(&buffer[..progress.produced]);
    }
    loop {
        let progress = encoder.finish(&mut buffer);
        streamed.extend_from_slice(&buffer[..progress.produced]);
        if matches!(progress.status, brutli::Status::Done) {
            break;
        }
    }
    assert_eq!(streamed, encoded);
    assert_eq!(decompress(&encoded, source.len()).unwrap(), source);
    let mut decoded = vec![0; source.len() + 1];
    let info = brotli_decompressor::brotli_decode(&encoded, &mut decoded);
    assert!(matches!(
        info.result,
        brotli_decompressor::BrotliResult::ResultSuccess
    ));
    assert_eq!(&decoded[..info.decoded_size], source);
}
