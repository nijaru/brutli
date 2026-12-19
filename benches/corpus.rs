mod fixtures;
use std::io::Read;
use std::sync::LazyLock;

use divan::counter::BytesCount;

static ALICE: LazyLock<Vec<u8>> = LazyLock::new(|| fixtures::file("alice29.txt"));
static AS_YOU_LIKE_IT: LazyLock<Vec<u8>> = LazyLock::new(|| fixtures::file("asyoulik.txt"));
static LCET10: LazyLock<Vec<u8>> = LazyLock::new(|| fixtures::file("lcet10.txt"));
static PARADISE_LOST: LazyLock<Vec<u8>> = LazyLock::new(|| fixtures::file("plrabn12.txt"));
static BINAST: LazyLock<Vec<u8>> = LazyLock::new(|| fixtures::binast(0, 256 * 1024));
static BINAST_6M: LazyLock<Vec<u8>> = LazyLock::new(|| fixtures::binast(6 << 20, 256 * 1024));
static MAPS: LazyLock<Vec<u8>> = LazyLock::new(|| fixtures::file("mapsdatazrh"));
static REPEATED: LazyLock<Vec<u8>> = LazyLock::new(|| fixtures::file("compressed_repeated"));
static UTF8: LazyLock<Vec<u8>> = LazyLock::new(|| fixtures::file("cp852-utf8"));
static HTML: LazyLock<Vec<u8>> = LazyLock::new(fixtures::generated::html);
static CSS: LazyLock<Vec<u8>> = LazyLock::new(fixtures::generated::css);
static JSON: LazyLock<Vec<u8>> = LazyLock::new(fixtures::generated::json);
static JAVASCRIPT: LazyLock<Vec<u8>> = LazyLock::new(fixtures::generated::javascript);
static FONT: LazyLock<Vec<u8>> = LazyLock::new(fixtures::generated::font);
static STRUCTURED_BINARY: LazyLock<Vec<u8>> = LazyLock::new(fixtures::generated::structured_binary);
static INCOMPRESSIBLE: LazyLock<Vec<u8>> = LazyLock::new(fixtures::generated::incompressible);
static SMALL: LazyLock<Vec<u8>> = LazyLock::new(fixtures::generated::small);
static REAL_FONT: LazyLock<Vec<u8>> = LazyLock::new(|| fixtures::real::font().to_vec());
static REAL_CSS: LazyLock<Vec<u8>> = LazyLock::new(|| fixtures::real::css().to_vec());
static REAL_JSON: LazyLock<Vec<u8>> = LazyLock::new(|| fixtures::real::json().to_vec());
static REAL_HTML: LazyLock<Vec<u8>> = LazyLock::new(|| fixtures::real::html().to_vec());

// Run exactly one encoder in a fresh process for peak RSS measurements.
// Write the stream to stdout so validation doesn't affect the high-water mark.
fn encode_file(mut args: std::env::ArgsOs) {
    use std::io::Write;

    let encoder = args.next().expect("expected encoder");
    let quality: u8 = args
        .next()
        .expect("expected quality")
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(quality <= 11);
    let path = args.next().expect("expected input file");
    assert!(args.next().is_none());
    let source = std::fs::read(path).unwrap();
    let encoded = match encoder.to_str().unwrap() {
        "brutli" => brutli::compress_with_quality(&source, quality).unwrap(),
        "rust-brotli" => rust_brotli_compress(&source, quality),
        #[cfg(feature = "current-google-reference")]
        "google" => google::compress(&source, quality.into()),
        _ => panic!("unknown or unavailable encoder: {encoder:?}"),
    };
    std::io::stdout().write_all(&encoded).unwrap();
}

fn main() {
    let mut args = std::env::args_os();
    if args.nth(1).as_deref() == Some(std::ffi::OsStr::new("--encode-file")) {
        return encode_file(args);
    }
    print_ratio("alice29", &ALICE);
    print_ratio("asyoulik", &AS_YOU_LIKE_IT);
    print_ratio("lcet10", &LCET10);
    print_ratio("plrabn12", &PARADISE_LOST);
    print_ratio("binast-256k", &BINAST);
    print_ratio("binast-6m", &BINAST_6M);
    print_ratio("maps", &MAPS);
    print_ratio("compressed-repeated", &REPEATED);
    print_ratio("utf8", &UTF8);
    print_ratio("html", &HTML);
    print_ratio("css", &CSS);
    print_ratio("json", &JSON);
    print_ratio("javascript", &JAVASCRIPT);
    print_ratio("font", &FONT);
    print_ratio("structured-binary", &STRUCTURED_BINARY);
    print_ratio("incompressible", &INCOMPRESSIBLE);
    print_ratio("small", &SMALL);
    print_ratio("real-font", &REAL_FONT);
    print_ratio("real-css", &REAL_CSS);
    print_ratio("real-json", &REAL_JSON);
    print_ratio("real-html", &REAL_HTML);
    divan::main();
}

fn rust_brotli_compress(source: &[u8], quality: u8) -> Vec<u8> {
    let mut reader = brotli::CompressorReader::new(source, 4096, quality.into(), 22);
    let mut output = Vec::new();
    reader.read_to_end(&mut output).unwrap();
    output
}

fn validate(source: &[u8], compressed: &[u8], encoder: &str) {
    let decoded = brutli::decompress(compressed, source.len())
        .unwrap_or_else(|error| panic!("{encoder} corpus fixture did not decode: {error}"));
    assert_eq!(decoded, source, "{encoder} corpus fixture mismatch");
}

const QUALITIES: [u8; 3] = [5, 10, 11];

fn print_ratio(name: &str, source: &[u8]) {
    for quality in QUALITIES {
        let encoded = brutli::compress_with_quality(source, quality).unwrap();
        validate(source, &encoded, "Brutli");
        print!(
            "corpus {name} q{quality}: source={} brutli={}",
            source.len(),
            encoded.len()
        );
        #[cfg(feature = "current-google-reference")]
        {
            let google = google::compress(source, quality.into());
            validate(source, &google, "Google Brotli");
            print!(" google={}", google.len());
        }
        let rust_brotli = rust_brotli_compress(source, quality);
        validate(source, &rust_brotli, "rust-brotli");
        print!(" rust_brotli={}", rust_brotli.len());
        println!();
    }
}

#[cfg(feature = "current-google-reference")]
mod google;

macro_rules! corpus_benches {
    ($name:ident, $case:ident) => {
        mod $name {
            use super::*;

            #[divan::bench(args = QUALITIES)]
            fn brutli(bencher: divan::Bencher<'_, '_>, quality: u8) {
                let source = $case.as_slice();
                bencher.counter(BytesCount::new(source.len())).bench(|| {
                    brutli::compress_with_quality(divan::black_box(source), quality).unwrap()
                });
            }

            #[cfg(feature = "current-google-reference")]
            #[divan::bench(args = QUALITIES)]
            fn google_brotli(bencher: divan::Bencher<'_, '_>, quality: u8) {
                let source = $case.as_slice();
                bencher
                    .counter(BytesCount::new(source.len()))
                    .bench(|| google::compress(divan::black_box(source), quality.into()));
            }

            #[divan::bench(args = QUALITIES)]
            fn rust_brotli(bencher: divan::Bencher<'_, '_>, quality: u8) {
                let source = $case.as_slice();
                bencher
                    .counter(BytesCount::new(source.len()))
                    .bench(|| rust_brotli_compress(divan::black_box(source), quality));
            }
        }
    };
}

corpus_benches!(alice29, ALICE);
corpus_benches!(asyoulik, AS_YOU_LIKE_IT);
corpus_benches!(lcet10, LCET10);
corpus_benches!(plrabn12, PARADISE_LOST);
corpus_benches!(binast_256k, BINAST);
corpus_benches!(binast_6m, BINAST_6M);
corpus_benches!(maps, MAPS);
corpus_benches!(compressed_repeated, REPEATED);
corpus_benches!(utf8, UTF8);
corpus_benches!(html, HTML);
corpus_benches!(css, CSS);
corpus_benches!(json, JSON);
corpus_benches!(javascript, JAVASCRIPT);
corpus_benches!(font, FONT);
corpus_benches!(structured_binary, STRUCTURED_BINARY);
corpus_benches!(incompressible, INCOMPRESSIBLE);
corpus_benches!(small, SMALL);
corpus_benches!(real_font, REAL_FONT);
corpus_benches!(real_css, REAL_CSS);
corpus_benches!(real_json, REAL_JSON);
corpus_benches!(real_html, REAL_HTML);
