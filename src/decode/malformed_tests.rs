use super::decoder::Decoder as CoreDecoder;
use crate::{DecodeError, Decoder, Status};

const REPETITIVE_STREAM: &[u8] = &[
    0xe2, 0x0e, 0x00, 0x80, 0xc0, 0x0e, 0xd8, 0xdc, 0x65, 0x2e, 0x44, 0x6c, 0x71, 0x60, 0xdd, 0x31,
];

const BINARY_PATTERN_STREAM: &[u8] = &[
    0xe2, 0x0f, 0x00, 0x80, 0x78, 0x00, 0x1c, 0x4f, 0x43, 0x7c, 0x01, 0x2c, 0xc1, 0xcf, 0x0a, 0x28,
    0xa7, 0xfb, 0xfc, 0x18, 0x00, 0xc2, 0xba, 0x01,
];

// Node.js regression case for CVE-2026-111497: a stream that declares one
// block type and then attempts a block switch.
const INVALID_BLOCK_SWITCH_STREAM: &[u8] = &[
    0x20, 0x00, 0x10, 0x41, 0x41, 0x41, 0xfc, 0xff, 0xff, 0x07, 0x00, 0x22, 0x28, 0xf0, 0x0b, 0x60,
    0xf7, 0xf4, 0x1f, 0x00, 0x00, 0x00,
];

fn drive_bounded(input: &[u8]) {
    let mut decoder = CoreDecoder::default();
    let mut input_offset = 0;
    let mut total_output = 0;

    for _ in 0..10_000 {
        let mut output = [0; 127];
        let result = match decoder.process(&input[input_offset..], &mut output) {
            Ok(result) => result,
            Err(_) => return,
        };

        input_offset += result.consumed;
        total_output += result.produced;
        assert!(input_offset <= input.len());

        if total_output > 64 * 1024 {
            return;
        }

        match result.status {
            Status::Done => return,
            Status::NeedInput if input_offset == input.len() => return,
            Status::NeedInput | Status::NeedOutput => {
                assert!(
                    result.consumed != 0 || result.produced != 0,
                    "decoder stalled with input remaining"
                );
            }
        }
    }

    panic!("decoder exceeded bounded malformed-input work");
}

#[test]
fn every_reference_prefix_needs_input_until_eof() {
    use std::io::{ErrorKind, Read};

    for stream in [REPETITIVE_STREAM, BINARY_PATTERN_STREAM] {
        let expected = crate::decompress(stream, 1024).unwrap();
        for end in 0..stream.len() {
            let prefix = &stream[..end];
            let eof = DecodeError::UnexpectedEof;
            assert_eq!(crate::decompress(prefix, expected.len()), Err(eof));

            // Drain pending copies one byte at a time before declaring EOF.
            let mut decoder = Decoder::with_output_limit(expected.len());
            let mut remaining = prefix;
            let mut byte = [0];
            loop {
                let offset = decoder.total_output();
                let step = decoder.process(remaining, &mut byte).unwrap();
                remaining = &remaining[step.consumed..];
                assert_eq!(
                    &byte[..step.produced],
                    &expected[offset..offset + step.produced]
                );
                match step.status {
                    Status::NeedOutput => assert_eq!(step.produced, 1),
                    Status::NeedInput => break,
                    Status::Done => panic!("stream completed at byte {end} of {}", stream.len()),
                }
            }
            assert!(remaining.is_empty());
            assert_eq!(decoder.finish(&mut byte), Err(eof));
            assert_eq!(decoder.process(&stream[end..], &mut byte), Err(eof));

            let mut reader = crate::DecoderReader::new(prefix);
            let mut decoded = Vec::new();
            let error = reader.read_to_end(&mut decoded).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
            assert!(expected.starts_with(&decoded));
            assert_eq!(reader.decoder().total_output(), decoded.len());
            assert_eq!(
                reader.read(&mut byte).unwrap_err().kind(),
                ErrorKind::UnexpectedEof
            );
        }
    }
}

#[test]
fn every_single_bit_reference_mutation_is_handled_without_panicking() {
    for stream in [REPETITIVE_STREAM, BINARY_PATTERN_STREAM] {
        for byte_index in 0..stream.len() {
            for bit in 0..8 {
                let mut mutated = stream.to_vec();
                mutated[byte_index] ^= 1 << bit;
                drive_bounded(&mutated);
            }
        }
    }
}

#[test]
fn rejects_invalid_single_type_block_switch_without_panicking() {
    for chunk in [1, INVALID_BLOCK_SWITCH_STREAM.len()] {
        let mut decoder = Decoder::new();
        let mut offset = 0;
        let mut output = [0; 8192];
        let mut produced = 0;
        let mut error = None;

        for _ in 0..1_000_000 {
            let progress = if offset < INVALID_BLOCK_SWITCH_STREAM.len() {
                let end = (offset + chunk).min(INVALID_BLOCK_SWITCH_STREAM.len());
                decoder.process(&INVALID_BLOCK_SWITCH_STREAM[offset..end], &mut output)
            } else {
                decoder.finish(&mut output)
            };

            match progress {
                Ok(progress) => {
                    offset += progress.consumed;
                    produced += progress.produced;
                    assert!(
                        produced <= 32 * 1024 * 1024,
                        "invalid stream produced {produced} bytes before failing"
                    );
                    if progress.status == Status::Done {
                        break;
                    }
                }
                Err(err) => {
                    error = Some(err);
                    break;
                }
            }
        }

        assert_eq!(
            error,
            Some(DecodeError::InvalidCompressedData),
            "chunk size {chunk}"
        );
    }
}

#[test]
fn output_limit_bounds_invalid_single_type_block_switch_work() {
    let limit = 1024 * 1024;
    let mut decoder = Decoder::with_output_limit(limit);
    let mut offset = 0;
    let mut output = [0; 8192];

    for _ in 0..1_000_000 {
        let progress = if offset < INVALID_BLOCK_SWITCH_STREAM.len() {
            decoder.process(&INVALID_BLOCK_SWITCH_STREAM[offset..], &mut output)
        } else {
            decoder.finish(&mut output)
        };

        match progress {
            Ok(progress) => {
                offset += progress.consumed;
                assert!(offset <= INVALID_BLOCK_SWITCH_STREAM.len());
                assert!(decoder.total_output() <= limit);
                assert!(
                    progress.consumed != 0 || progress.produced != 0,
                    "decoder stalled"
                );
                if progress.status == Status::Done {
                    panic!("decoder accepted an invalid block switch");
                }
            }
            Err(DecodeError::OutputLimitExceeded { limit: actual }) => {
                assert_eq!(actual, limit);
                assert!(decoder.total_output() <= limit);
                return;
            }
            Err(DecodeError::InvalidCompressedData) => {
                assert!(decoder.total_output() <= limit);
                return;
            }
            Err(err) => panic!("unexpected error: {err:?}"),
        }
    }

    panic!("decoder exceeded bounded invalid-input work");
}

#[test]
fn deterministic_arbitrary_inputs_are_handled_without_panicking() {
    let mut state = 0x9e37_79b9_u32;

    for length in 1..=64 {
        for _ in 0..8 {
            let mut input = Vec::with_capacity(length);
            for _ in 0..length {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                input.push(state as u8);
            }
            drive_bounded(&input);
        }
    }
}
