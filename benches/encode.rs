use std::io::Read;
use std::sync::LazyLock;

mod fixtures;

use divan::counter::BytesCount;

struct Case {
    source: Vec<u8>,
}

impl Case {
    fn new(source: Vec<u8>) -> Self {
        for quality in [1, 5] {
            let brutli = brutli::compress_with_quality(&source, quality as u8).unwrap();
            validate(&source, &brutli, "Brutli");
            let rust = rust_brotli_compress(&source, quality);
            validate(&source, &rust, "rust-brotli");
        }
        validate_google(&source);

        Self { source }
    }
}

static TEXT: LazyLock<Case> = LazyLock::new(|| {
    Case::new(
        b"Brotli combines a modern LZ77 variant with Huffman coding and a static dictionary. "
            .repeat(1024),
    )
});

static REPETITIVE: LazyLock<Case> =
    LazyLock::new(|| Case::new(b"abc123abc123abc123abc123".repeat(4096)));

static HTML: LazyLock<Case> = LazyLock::new(|| Case::new(fixtures::generated::html()));
static JSON: LazyLock<Case> = LazyLock::new(|| Case::new(fixtures::generated::json()));
static JAVASCRIPT: LazyLock<Case> = LazyLock::new(|| Case::new(fixtures::generated::javascript()));
static STRUCTURED_BINARY: LazyLock<Case> =
    LazyLock::new(|| Case::new(fixtures::generated::structured_binary()));

static BINARY: LazyLock<Case> = LazyLock::new(|| Case::new(fixtures::generated::incompressible()));

fn main() {
    print_ratio("text", &TEXT);
    print_ratio("repetitive", &REPETITIVE);
    print_ratio("html", &HTML);
    print_ratio("json", &JSON);
    print_ratio("javascript", &JAVASCRIPT);
    print_ratio("structured_binary", &STRUCTURED_BINARY);
    print_ratio("binary", &BINARY);
    divan::main();
}

fn validate(source: &[u8], compressed: &[u8], encoder: &str) {
    let decoded = brutli::decompress(compressed, source.len())
        .unwrap_or_else(|error| panic!("{encoder} benchmark fixture did not decode: {error}"));
    assert_eq!(decoded, source, "{encoder} benchmark fixture mismatch");
}

fn print_ratio(name: &str, case: &Case) {
    for quality in [1, 5] {
        let source = &case.source;
        let brutli = brutli::compress_with_quality(source, quality as u8).unwrap();
        let rust = rust_brotli_compress(source, quality);
        print!(
            "bytes {name} q{quality}: source={} brutli={} rust={}",
            source.len(),
            brutli.len(),
            rust.len(),
        );
        #[cfg(feature = "current-google-reference")]
        print!(" google={}", google_brotli_compress(source, quality).len());
        println!();
    }
}

fn rust_brotli_compress(source: &[u8], quality: u32) -> Vec<u8> {
    let mut encoder = brotli::CompressorReader::new(source, 4096, quality, 22);
    let mut compressed = Vec::new();
    encoder.read_to_end(&mut compressed).unwrap();
    compressed
}

#[cfg(feature = "current-google-reference")]
fn validate_google(source: &[u8]) {
    for quality in [1, 5] {
        let google = google_brotli_compress(source, quality);
        validate(source, &google, "Google Brotli");
    }
}

#[cfg(not(feature = "current-google-reference"))]
fn validate_google(_: &[u8]) {}

#[cfg(feature = "current-google-reference")]
mod google;
#[cfg(feature = "current-google-reference")]
use google::compress as google_brotli_compress;

fn bench_brutli(bencher: divan::Bencher<'_, '_>, case: &'static Case, quality: u8) {
    bencher
        .counter(BytesCount::new(case.source.len()))
        .bench(|| {
            brutli::compress_with_quality(divan::black_box(case.source.as_slice()), quality)
                .unwrap()
        });
}

fn bench_rust_brotli(bencher: divan::Bencher<'_, '_>, case: &'static Case, quality: u32) {
    bencher
        .counter(BytesCount::new(case.source.len()))
        .bench(|| rust_brotli_compress(divan::black_box(case.source.as_slice()), quality));
}

#[cfg(feature = "current-google-reference")]
fn bench_google_brotli(bencher: divan::Bencher<'_, '_>, case: &'static Case, quality: u32) {
    bencher
        .counter(BytesCount::new(case.source.len()))
        .bench(|| google_brotli_compress(divan::black_box(case.source.as_slice()), quality));
}

// Hold the source and output constant so the only variable is encoder reuse.
#[divan::bench(args = [false, true])]
fn q9_reset(bencher: divan::Bencher<'_, '_>, reuse: bool) {
    let source = STRUCTURED_BINARY.source.as_slice();
    let options = brutli::EncoderOptions {
        quality: 9,
        ..Default::default()
    };
    let mut output = vec![0; source.len() + 16];
    let encode = |encoder: &mut brutli::Encoder, output: &mut [u8]| {
        let step = encoder.process(source, output);
        assert_eq!(step.consumed, source.len());
        let end = encoder.finish(&mut output[step.produced..]);
        assert_eq!(end.status, brutli::Status::Done);
        step.produced + end.produced
    };
    let mut encoder = brutli::Encoder::with_options(options).unwrap();
    let length = encode(&mut encoder, &mut output);
    assert_eq!(
        &output[..length],
        brutli::compress_with_options(source, options).unwrap()
    );
    let mut saved = reuse.then_some(encoder);
    bencher
        .counter(BytesCount::new(source.len()))
        .bench_local(|| {
            if let Some(encoder) = &mut saved {
                encoder.reset();
                encode(encoder, &mut output)
            } else {
                encode(
                    &mut brutli::Encoder::with_options(options).unwrap(),
                    &mut output,
                )
            }
        });
}

macro_rules! encode_benches {
    ($name:ident, $case:ident) => {
        mod $name {
            use super::*;

            #[divan::bench]
            fn brutli_q1(bencher: divan::Bencher<'_, '_>) {
                bench_brutli(bencher, &$case, 1);
            }

            #[divan::bench]
            fn brutli_q5(bencher: divan::Bencher<'_, '_>) {
                bench_brutli(bencher, &$case, 5);
            }

            #[divan::bench]
            fn rust_brotli_q1(bencher: divan::Bencher<'_, '_>) {
                bench_rust_brotli(bencher, &$case, 1);
            }

            #[divan::bench]
            fn rust_brotli_q5(bencher: divan::Bencher<'_, '_>) {
                bench_rust_brotli(bencher, &$case, 5);
            }

            #[cfg(feature = "current-google-reference")]
            #[divan::bench]
            fn google_brotli_q1(bencher: divan::Bencher<'_, '_>) {
                bench_google_brotli(bencher, &$case, 1);
            }

            #[cfg(feature = "current-google-reference")]
            #[divan::bench]
            fn google_brotli_q5(bencher: divan::Bencher<'_, '_>) {
                bench_google_brotli(bencher, &$case, 5);
            }
        }
    };
}

encode_benches!(text, TEXT);
encode_benches!(repetitive, REPETITIVE);
encode_benches!(html, HTML);
encode_benches!(json, JSON);
encode_benches!(javascript, JAVASCRIPT);
encode_benches!(structured_binary, STRUCTURED_BINARY);
encode_benches!(binary, BINARY);
