//! Extended interoperability checks for release candidates. Run in release mode
//! so the high-quality parsers and large windows don't dominate debug CI.
use std::io::Read;

use brutli::{DecodeError, Decoder, EncoderMode, EncoderOptions, Status, compress_with_options};

fn check_stream(encoded: &[u8], source: &[u8], input_chunk: usize, output_chunk: usize) {
    let mut decoder = Decoder::with_output_limit(source.len());
    let mut consumed = 0;
    let mut produced = 0;
    let mut output = vec![0; output_chunk];
    loop {
        let end = (consumed + input_chunk).min(encoded.len());
        let progress = if consumed == encoded.len() {
            decoder.finish(&mut output)
        } else {
            decoder.process(&encoded[consumed..end], &mut output)
        }
        .unwrap();
        consumed += progress.consumed;
        assert!(consumed <= end);
        assert_eq!(
            &output[..progress.produced],
            &source[produced..produced + progress.produced]
        );
        produced += progress.produced;
        assert_eq!(decoder.total_output(), produced);
        match progress.status {
            Status::NeedInput => assert_eq!(consumed, end),
            Status::NeedOutput => assert_eq!(progress.produced, output_chunk),
            Status::Done => break,
        }
        assert!(progress.consumed + progress.produced > 0);
    }
    assert_eq!((consumed, produced), (encoded.len(), source.len()));
}

#[test]
#[ignore = "extended release qualification"]
fn all_qualities_windows_and_modes() {
    // Cross small history windows repeatedly and mix text with binary data.
    let mut source = Vec::new();
    for i in 0..=255_u8 {
        source
            .extend_from_slice(b"A short paragraph with dictionary words and repeated patterns. ");
        source.extend((0..32_u8).map(|j| i.wrapping_mul(j)));
    }
    let mut decoded = vec![0; source.len() + 1];
    for quality in 0..=11 {
        for window_bits in 10..=24 {
            eprintln!("quality={quality} window_bits={window_bits}");
            let mut reference = Vec::new();
            brotli::CompressorReader::new(&source[..], 4096, quality.into(), window_bits.into())
                .read_to_end(&mut reference)
                .unwrap();
            for (input, output) in [(1, 257), (113, 1), (4096, 8192)] {
                check_stream(&reference, &source, input, output);
            }
            for mode in [EncoderMode::Generic, EncoderMode::Text, EncoderMode::Font] {
                let options = EncoderOptions {
                    quality,
                    window_bits,
                    mode,
                };
                let encoded = compress_with_options(&source, options).unwrap();
                decoded.fill(0);
                let info = brotli_decompressor::brotli_decode(&encoded, &mut decoded);
                assert!(
                    matches!(
                        info.result,
                        brotli_decompressor::BrotliResult::ResultSuccess
                    ),
                    "{options:?}"
                );
                assert_eq!(&decoded[..info.decoded_size], source, "{options:?}");
                decoded.fill(0);
                let mut limited = Decoder::with_limits(brutli::DecoderLimits {
                    max_output_size: source.len(),
                    max_window_bits: window_bits,
                });
                let progress = limited.process(&encoded, &mut decoded).unwrap();
                assert_eq!(progress.status, Status::Done);
                assert_eq!(progress.consumed, encoded.len());
                assert_eq!(&decoded[..progress.produced], source);
                let mut narrow = Decoder::with_max_window_bits(window_bits - 1);
                assert_eq!(
                    narrow.process(&encoded, &mut decoded),
                    Err(DecodeError::WindowLimitExceeded {
                        window_bits,
                        max_window_bits: window_bits - 1,
                    }),
                    "{options:?}"
                );
                let mut short = Decoder::with_limits(brutli::DecoderLimits {
                    max_output_size: source.len() - 1,
                    max_window_bits: window_bits,
                });
                let error = DecodeError::OutputLimitExceeded {
                    limit: source.len() - 1,
                };
                assert_eq!(short.process(&encoded, &mut decoded), Err(error));
                assert_eq!(short.finish(&mut decoded), Err(error));
            }
        }
    }
}
