#![no_main]

use brutli::{EncoderMode, EncoderOptions};
use libfuzzer_sys::fuzz_target;

const MAX_INPUT: usize = 64 * 1024;

fuzz_target!(|data: &[u8]| {
    let (&selector, input) = data.split_first().unwrap_or((&5, &[]));
    let input = &input[..input.len().min(MAX_INPUT)];
    let options = EncoderOptions {
        quality: selector % 12,
        mode: match (selector / 12) % 3 {
            0 => EncoderMode::Generic,
            1 => EncoderMode::Text,
            _ => EncoderMode::Font,
        },
        window_bits: [10, 16, 22, 24][usize::from(selector / 36) % 4],
    };
    let encoded = brutli::compress_with_options(input, options).unwrap();
    let decoded = brutli::decompress(&encoded, input.len()).expect("Brutli must decode its output");
    assert_eq!(decoded, input);

    // An independent decoder catches matching mistakes in our encoder and decoder.
    let mut reference = vec![0; input.len() + 1];
    let info = brotli_decompressor::brotli_decode(&encoded, &mut reference);
    assert!(matches!(
        info.result,
        brotli_decompressor::BrotliResult::ResultSuccess
    ));
    assert_eq!(&reference[..info.decoded_size], input);
});
