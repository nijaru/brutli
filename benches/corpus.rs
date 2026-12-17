use std::fs;
use std::sync::LazyLock;

use divan::counter::BytesCount;

const GOOGLE_TESTDATA: &str = "google-brotli/tests/testdata";

struct Case {
    source: Vec<u8>,
}

impl Case {
    fn from_file(name: &str) -> Self {
        let source = fs::read(format!("{GOOGLE_TESTDATA}/{name}"))
            .unwrap_or_else(|error| panic!("failed to read {name}: {error}"));
        Self { source }
    }

    fn from_file_prefix(name: &str, bytes: usize) -> Self {
        let mut source = fs::read(format!("{GOOGLE_TESTDATA}/{name}"))
            .unwrap_or_else(|error| panic!("failed to read {name}: {error}"));
        source.truncate(bytes);
        Self { source }
    }
}

static ALICE: LazyLock<Case> = LazyLock::new(|| Case::from_file("alice29.txt"));
static AS_YOU_LIKE_IT: LazyLock<Case> = LazyLock::new(|| Case::from_file("asyoulik.txt"));
static LCET10: LazyLock<Case> = LazyLock::new(|| Case::from_file("lcet10.txt"));
static PARADISE_LOST: LazyLock<Case> = LazyLock::new(|| Case::from_file("plrabn12.txt"));
static BINAST: LazyLock<Case> = LazyLock::new(|| Case::from_file_prefix("bb.binast", 256 * 1024));

fn main() {
    print_ratio("alice29", &ALICE);
    print_ratio("asyoulik", &AS_YOU_LIKE_IT);
    print_ratio("lcet10", &LCET10);
    print_ratio("plrabn12", &PARADISE_LOST);
    print_ratio("binast-256k", &BINAST);
    divan::main();
}

fn validate(source: &[u8], compressed: &[u8], encoder: &str) {
    let decoded = brutli::decompress(compressed, source.len())
        .unwrap_or_else(|error| panic!("{encoder} corpus fixture did not decode: {error}"));
    assert_eq!(decoded, source, "{encoder} corpus fixture mismatch");
}

const QUALITIES: [u8; 3] = [5, 10, 11];

fn print_ratio(name: &str, case: &Case) {
    let source = &case.source;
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
                let source = $case.source.as_slice();
                bencher.counter(BytesCount::new(source.len())).bench(|| {
                    brutli::compress_with_quality(divan::black_box(source), quality).unwrap()
                });
            }

            #[cfg(feature = "current-google-reference")]
            #[divan::bench(args = QUALITIES)]
            fn google_brotli(bencher: divan::Bencher<'_, '_>, quality: u8) {
                let source = $case.source.as_slice();
                bencher
                    .counter(BytesCount::new(source.len()))
                    .bench(|| google::compress(divan::black_box(source), quality.into()));
            }
        }
    };
}

corpus_benches!(alice29, ALICE);
corpus_benches!(asyoulik, AS_YOU_LIKE_IT);
corpus_benches!(lcet10, LCET10);
corpus_benches!(plrabn12, PARADISE_LOST);
corpus_benches!(binast_256k, BINAST);
