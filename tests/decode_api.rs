use brutli::{DecodeError, Decoder, Status, compress, decompress};

const COMPRESSED: &[u8] = &[
    0xe2, 0x0e, 0x00, 0x80, 0xc0, 0x0e, 0xd8, 0xdc, 0x65, 0x2e, 0x44, 0x6c, 0x71, 0x60, 0xdd, 0x31,
];

fn expected() -> Vec<u8> {
    b"abc123".repeat(20)
}

#[test]
fn incremental_api_resumes_across_small_output_buffers() {
    let mut decoder = Decoder::new();
    let mut input_offset = 0;
    let mut decoded = Vec::new();

    for _ in 0..1024 {
        let mut output = [0_u8; 3];
        let progress = decoder
            .process(&COMPRESSED[input_offset..], &mut output)
            .unwrap();
        input_offset += progress.consumed;
        decoded.extend_from_slice(&output[..progress.produced]);

        match progress.status {
            Status::NeedInput => panic!("complete reference stream unexpectedly needs input"),
            Status::NeedOutput => {}
            Status::Done => {
                assert_eq!(input_offset, COMPRESSED.len());
                assert_eq!(decoder.total_output(), expected().len());
                assert_eq!(decoded, expected());
                return;
            }
        }
    }

    panic!("incremental decoder did not terminate");
}

#[test]
fn lookahead_preserves_the_next_stream_across_input_and_output_splits() {
    let joined = [COMPRESSED, COMPRESSED].concat();
    for split in 0..=COMPRESSED.len() {
        for chunk in [1, 3, 8, 120] {
            let mut decoder = Decoder::new();
            let mut offset = 0;
            let mut end = split;
            let mut output = Vec::new();
            let mut buf = [0; 120];
            loop {
                let step = decoder
                    .process(&joined[offset..end], &mut buf[..chunk])
                    .unwrap();
                offset += step.consumed;
                assert!(offset <= COMPRESSED.len());
                output.extend_from_slice(&buf[..step.produced]);
                match step.status {
                    Status::NeedInput => {
                        assert_eq!(offset, end);
                        assert!(end < joined.len());
                        end = joined.len();
                    }
                    Status::NeedOutput => assert_eq!(step.produced, chunk),
                    Status::Done => break,
                }
                assert!(output.len() <= 120);
            }
            assert_eq!(output, expected());
            assert_eq!(&joined[offset..], COMPRESSED);
        }
    }
}

#[test]
fn bulk_and_incremental_decoding_preserve_both_buffer_suffixes() {
    use std::io::Read;

    // Mix literal runs, dictionary words and backreferences in a stream
    // produced independently of Brutli's encoder.
    let mut source = Vec::new();
    let mut seed = 0x243f_6a88_u32;
    for i in 0..256 {
        for _ in 0..i % 73 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            source.push(seed as u8 & 0x7f);
        }
        source.extend_from_slice(b" compression and transformation ");
    }
    let mut input = Vec::new();
    brotli::CompressorReader::new(source.as_slice(), 4096, 5, 16)
        .read_to_end(&mut input)
        .unwrap();
    let end = input.len();
    input.extend_from_slice(&[0x5a; 80]);
    for (read, write) in [
        (1, 64),
        (48, 16),
        (49, 17),
        (64, 15),
        (128, 63),
        (input.len(), 512),
    ] {
        let mut decoder = Decoder::new();
        let (mut consumed, mut produced) = (0, 0);
        loop {
            let mut output = [0xa5; 512];
            let stop = (consumed + read).min(input.len());
            let step = decoder
                .process(&input[consumed..stop], &mut output[..write])
                .unwrap();
            consumed += step.consumed;
            assert!(consumed <= end);
            assert_eq!(
                &output[..step.produced],
                &source[produced..produced + step.produced]
            );
            assert!(output[step.produced..].iter().all(|&byte| byte == 0xa5));
            produced += step.produced;
            match step.status {
                Status::Done => break,
                Status::NeedInput => assert_eq!(consumed, stop),
                Status::NeedOutput => assert_eq!(step.produced, write),
            }
        }
        assert_eq!((consumed, produced), (end, source.len()));
    }
}

#[test]
fn one_shot_decode_is_strict_and_bounded() {
    assert_eq!(
        decompress(COMPRESSED, expected().len()).unwrap(),
        expected()
    );

    assert_eq!(
        decompress(COMPRESSED, expected().len() - 1),
        Err(DecodeError::OutputLimitExceeded {
            limit: expected().len() - 1,
        })
    );

    let mut with_trailing = COMPRESSED.to_vec();
    with_trailing.push(0);
    assert_eq!(
        decompress(&with_trailing, expected().len()),
        Err(DecodeError::TrailingData { remaining: 1 })
    );
}

#[test]
fn one_shot_keeps_backreferences_across_output_growth() {
    use std::io::Read;

    // Repeat a non-power-of-two period across several growth boundaries.
    let source: Vec<_> = (0..8191_u32)
        .map(|i| i.wrapping_mul(2654435761).rotate_left(i % 32) as u8)
        .cycle()
        .take(400_003)
        .collect();
    let mut wire = Vec::new();
    brotli::CompressorReader::new(source.as_slice(), 4096, 5, 22)
        .read_to_end(&mut wire)
        .unwrap();
    assert!(wire.len() < source.len() / 10);
    assert_eq!(decompress(&wire, usize::MAX).unwrap(), source);
    assert_eq!(decompress(&wire, source.len()).unwrap(), source);
    for limit in [131_071, 131_072, 131_073, source.len() - 1] {
        assert_eq!(
            decompress(&wire, limit),
            Err(DecodeError::OutputLimitExceeded { limit })
        );
    }
    wire.push(0);
    assert_eq!(
        decompress(&wire, source.len()),
        Err(DecodeError::TrailingData { remaining: 1 })
    );
}

#[test]
fn one_shot_and_streaming_share_resource_limits() {
    use brutli::{DecoderLimits, decompress_with_limits};

    let source = expected();
    let encoded = compress(&source);
    let limits = DecoderLimits {
        max_output_size: source.len(),
        max_window_bits: 22,
    };
    assert_eq!(decompress_with_limits(&encoded, limits).unwrap(), source);
    for (limits, error) in [
        (
            DecoderLimits {
                max_window_bits: 21,
                ..limits
            },
            DecodeError::WindowLimitExceeded {
                window_bits: 22,
                max_window_bits: 21,
            },
        ),
        (
            DecoderLimits {
                max_output_size: source.len() - 1,
                ..limits
            },
            DecodeError::OutputLimitExceeded {
                limit: source.len() - 1,
            },
        ),
    ] {
        assert_eq!(decompress_with_limits(&encoded, limits), Err(error));
        let mut decoder = Decoder::with_limits(limits);
        assert_eq!(
            decoder.process(&encoded, &mut vec![0; source.len()]),
            Err(error)
        );
    }
}

#[test]
fn total_output_counts_only_successful_calls() {
    let wire = compress(b"more than four bytes");
    let mut decoder = Decoder::with_output_limit(4);
    let first = decoder.process(&wire, &mut [0; 2]).unwrap();
    assert_eq!(first.produced, 2);
    let error = DecodeError::OutputLimitExceeded { limit: 4 };
    assert_eq!(
        decoder.process(&wire[first.consumed..], &mut [0; 8]),
        Err(error)
    );
    assert_eq!(decoder.total_output(), first.produced);
    assert_eq!(decoder.finish(&mut [0; 8]), Err(error));
    assert_eq!(decoder.total_output(), first.produced);
}

#[test]
fn exact_output_limit_distinguishes_done_from_overflow() {
    let source: Vec<u8> = (0..8192).map(|index| (index % 251) as u8).collect();
    let compressed = compress(&source);

    assert_eq!(decompress(&compressed, source.len()).unwrap(), source);
    assert_eq!(
        decompress(&compressed, source.len() - 1),
        Err(DecodeError::OutputLimitExceeded {
            limit: source.len() - 1,
        })
    );

    let mut decoder = Decoder::with_output_limit(source.len());
    let mut output = vec![0_u8; source.len()];
    let mut input_offset = 0;
    let mut produced = 0;

    loop {
        let progress = if input_offset < compressed.len() {
            decoder
                .process(&compressed[input_offset..], &mut output[produced..])
                .unwrap()
        } else {
            decoder.finish(&mut output[produced..]).unwrap()
        };
        input_offset += progress.consumed;
        produced += progress.produced;

        match progress.status {
            Status::Done => break,
            Status::NeedOutput => assert!(produced < output.len()),
            Status::NeedInput => assert_eq!(input_offset, compressed.len()),
        }
    }

    assert_eq!(produced, source.len());
    assert_eq!(output, source);
}

#[test]
fn zero_output_limit_accepts_empty_stream() {
    let compressed = compress(b"");
    assert_eq!(decompress(&compressed, 0), Ok(Vec::new()));
}

#[test]
fn zero_output_limit_rejects_nonempty_stream() {
    let compressed = compress(b"x");
    assert_eq!(
        decompress(&compressed, 0),
        Err(DecodeError::OutputLimitExceeded { limit: 0 })
    );
}

#[test]
fn finish_reports_truncated_input() {
    let mut decoder = Decoder::new();
    let mut output = [0_u8; 256];
    let progress = decoder
        .process(&COMPRESSED[..COMPRESSED.len() - 1], &mut output)
        .unwrap();
    assert_eq!(progress.status, Status::NeedInput);

    assert_eq!(decoder.finish(&mut output), Err(DecodeError::UnexpectedEof));
    assert_terminal_error(&mut decoder, COMPRESSED, DecodeError::UnexpectedEof);
}

#[test]
fn window_limit_rejection_is_terminal() {
    let mut decoder = Decoder::with_max_window_bits(20);
    // A complete empty stream with WBITS=24 must stay rejected on retry.
    let input = [0x3f];
    let error = DecodeError::WindowLimitExceeded {
        window_bits: 24,
        max_window_bits: 20,
    };

    assert_eq!(decoder.process(&input, &mut []), Err(error));
    assert_terminal_error(&mut decoder, &input, error);
}

#[test]
fn format_and_output_limit_errors_are_terminal() {
    // Both compressed streams declare MLEN=1 and use single-symbol trees.
    // Command 16 inserts two bytes; command 130 copies a four-byte dictionary
    // word. Each exceeds the metablock length after decoding its extra bits.
    let insert_overflow = [0x02, 0x00, 0x00, 0x00, 0x44, 0x50, 0x40, 0x10, 0x00];
    let copy_overflow = [0x02, 0x00, 0x00, 0x00, 0x44, 0x50, 0x08, 0x12, 0x00];
    // The matching valid command-8 stream emits one 'A'; its unused final
    // alignment bit is set here. The Google C decoder also rejects it.
    let nonzero_padding = [0x02, 0x00, 0x00, 0x00, 0x44, 0x50, 0x20, 0x10, 0x80];
    let cases: [(Decoder, &[u8], DecodeError); 6] = [
        (
            Decoder::new(),
            &insert_overflow,
            DecodeError::InvalidCompressedData,
        ),
        (
            Decoder::new(),
            &copy_overflow,
            DecodeError::InvalidCompressedData,
        ),
        (Decoder::new(), &[0x11], DecodeError::InvalidStreamHeader),
        // Non-zero padding in an empty metablock is a header error.
        (Decoder::new(), &[0x86], DecodeError::InvalidMetaBlock),
        (
            Decoder::new(),
            &nonzero_padding,
            DecodeError::NonZeroPadding,
        ),
        (
            Decoder::with_output_limit(0),
            COMPRESSED,
            DecodeError::OutputLimitExceeded { limit: 0 },
        ),
    ];

    for (mut decoder, input, error) in cases {
        assert_eq!(decoder.process(input, &mut [0; 128]), Err(error));
        assert_terminal_error(&mut decoder, input, error);

        // Replay through buffered I/O, where errors must retain the typed cause
        // even when the source delivers one byte at a time.
        use std::io::{BufReader, ErrorKind, Read};
        let limit = match error {
            DecodeError::OutputLimitExceeded { limit } => limit,
            _ => 128,
        };
        assert_eq!(decompress(input, limit), Err(error));
        let mut reader = brutli::DecoderReader::with_decoder(
            BufReader::with_capacity(1, input),
            Decoder::with_output_limit(limit),
        );
        let mut decoded = Vec::new();
        for _ in 0..2 {
            let failure = reader.read_to_end(&mut decoded).unwrap_err();
            assert_eq!(failure.kind(), ErrorKind::InvalidData);
            assert_eq!(failure.downcast::<DecodeError>().unwrap(), error);
            assert_eq!(reader.decoder().total_output(), decoded.len());
        }
    }
}

fn assert_terminal_error(decoder: &mut Decoder, input: &[u8], error: DecodeError) {
    let total_output = decoder.total_output();
    let mut output = [0xa5; 128];
    for retry_input in [input, COMPRESSED, &[]] {
        assert_eq!(decoder.process(retry_input, &mut output), Err(error));
        assert_eq!(output, [0xa5; 128]);
        assert_eq!(decoder.total_output(), total_output);
    }
    assert_eq!(decoder.finish(&mut output), Err(error));
    assert_eq!(output, [0xa5; 128]);
    assert_eq!(decoder.total_output(), total_output);
}
