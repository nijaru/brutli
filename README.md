# brutli

Brutli is a native Rust implementation of RFC 7932.
The [design goal](DESIGN.md) is to compete with the fastest Brotli decoders
and compress to fewer bytes at comparable speeds.

**Experimental.** Both encoding and decoding support one-shot and incremental
use. Brutli is not ready for production, does not implement RFC 9841, and is
not a drop-in replacement for `rust-brotli`.

## Install

Brutli requires Rust 1.98 or newer and `std`. The crate is not published.
Depend on the Git repository (or a local path):

```toml
[dependencies]
brutli = { git = "https://github.com/nijaru/brutli" }
```

## Decoding

The one-shot API requires a maximum decoded size and rejects trailing bytes
after the Brotli stream:

```rust
let compressed = brutli::compress(b"Brotli data");
let decoded = brutli::decompress(&compressed, 16 * 1024 * 1024)?;
```

For incremental decoding, `Decoder` exposes output/window limits and explicit
`process` / `finish` calls:

```rust
use brutli::Decoder;

let limits = brutli::DecoderLimits {
    max_output_size: 16 * 1024 * 1024,
    max_window_bits: 22,
};
let mut decoder = Decoder::with_limits(limits);
let mut output = [0_u8; 8192];
let progress = decoder.process(&compressed, &mut output)?;
```

Use `brutli::decompress_with_limits(&compressed, limits)` to apply the same
limits in a one-shot call. For streaming, advance by `progress.consumed` and use only `output[..progress.produced]`.
Supply more input on `NeedInput` and a fresh output slice on `NeedOutput`.
After supplying all input, call `finish` until `Done` unless `process`
already returned `Done`. Decode errors are terminal.

`DecoderReader<R>` implements `std::io::Read` for `R: BufRead`. It stops at the
end of the first Brotli stream and preserves buffered trailing bytes:

```rust
use std::io::{Cursor, Read};

let decoder = brutli::Decoder::with_limits(limits);
let mut reader = brutli::DecoderReader::with_decoder(Cursor::new(&compressed), decoder);
let mut decoded = Vec::new();
reader.read_to_end(&mut decoded)?;
```

`Decoder::new` and `DecoderReader::new` leave decoded output unbounded. Use a
configured decoder for untrusted input. In the example above, the 16 MiB
output limit counts decoded bytes across calls. The window limit of 22 lets
the decoder grow its history buffer to 4 MiB (`2^22` bytes). These limits
don't cap total memory or CPU time. Budget separately for decoding tables,
caller buffers and concurrent streams.

For length-delimited messages, check the compressed length before decoding
and require the stream to end exactly at the frame boundary. See the
[`DecoderReader` example](src/reader.rs) for how to combine `Read::take`
with decoder limits. Set I/O deadlines separately on the underlying transport.

## Encoding

The default one-shot encoder uses quality 5 and `WBITS=22`:

```rust
let compressed = brutli::compress(b"Brotli data");
let compressed = brutli::compress_with_quality(b"Brotli data", 11)?;
```

`compress_with_options` accepts `EncoderOptions`:

```rust
use brutli::{EncoderMode, EncoderOptions, compress_with_options};

let compressed = compress_with_options(
    b"Brotli data",
    EncoderOptions {
        quality: 10,
        window_bits: 22,
        mode: EncoderMode::Generic,
    },
)?;
```

Both `Encoder::process` and `Decoder::process` return progress counts and a
`Status` (decoding can also return an error). **Input may be partially
consumed.** On `NeedOutput`, pass the unconsumed suffix again with fresh
output space. The encoder drains queued bytes before accepting another
chunk, so a slow consumer doesn't queue the entire stream.

Once all input has been consumed, call `finish` until it returns `Done`.
The first encoder `finish` closes input, even if output is still queued.
The encoder accepts qualities `0..=11` and window bits `10..=24`.

Qualities 0 and 1 use independent match searches per fragment. Qualities
2–9 use greedy parsing; qualities 6–9 widen the match search and
recent-distance probes incrementally, trading memory and time for smaller
output. Qualities 10 and 11 spend more time and memory searching for cheaper
command sequences and adapting literal trees to the input. Quality 11 uses a wide search on the second
pass and, for large non-text chunks, on the first pass too.

`EncoderMode::Font` changes distance coding at quality 4 and above.
`Text` and `Generic` currently use the same settings.

## Validation

```sh
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
```

The test suite includes reference differential tests, malformed and truncated
input cases, history-window wrap tests, and encoder interoperability checks. A
C CLI round-trip test runs when the `brotli` executable is installed; CI
installs it. Fuzz targets for decoding and encoder round trips are in `fuzz/`.

## Benchmarks

Decoder and encoder benchmarks compare Brutli with `rust-brotli` by default:

```sh
cargo bench --bench decode
cargo bench --bench encode
```

The default cases are synthetic. For real files, use the
[benchmark workflow](.github/workflows/benchmark.yml). It resolves the latest
stable Google Brotli release once, records reference revisions and links the
C libraries with `current-google-reference`.

| Benchmark | What it measures |
| --- | --- |
| `encode` | Compressed size and throughput at qualities 1 and 5 |
| `corpus` | File compression vs Google C and rust-brotli at qualities 5, 10 and 11 |
| `decode` | Direct buffers, 8 KiB output chunks and I/O adapters |

The `corpus` benchmark and the real-file cases in `decode` need a Google
Brotli checkout at `google-brotli/`. The latter also require
`current-google-reference` and compare every decoder on the same streams from
rust-brotli (`from_rust`) and Google Brotli (`from_google`) at qualities 5
and 11 with `WBITS=22`. Fixture compression and validation run outside the
timed loop.

Both file suites include map data, repeated compressed bytes, a 706-byte
UTF-8 sample and a 256 KiB BinAST slice starting at 6 MiB (`binast_6m`).
The `corpus` suite also adds deterministic HTML, CSS, JavaScript, JSON,
font-like structured binary, incompressible random data and a small HTML
sample alongside the reference text and binary fixtures. It also includes
pinned real-world samples: Share Tech Mono (font), Bootstrap grid CSS, a Vega
Datasets car JSON file, and the Project Gutenberg HTML edition of Alice.
Provenance and licenses are in `benches/fixtures/real/README.md`. Report
synthetic and real-world cases separately when comparing with older runs. The
original BinAST prefix remains 256 KiB for encoding and 512 KiB for decoding.

On Linux, `bash scripts/profile-decode.sh` uses `perf` and `jq`. Set
`GOOGLE_BROTLI_BUILD` to the directory containing the static Google libraries
to profile Alice at q5 and both BinAST slices and map data at q11 instead
of synthetic inputs.

### Peak encoder memory

Run one encoder per process. The script requires Bash, `jq`, the `brotli`
CLI and macOS or GNU `time`. Set `GOOGLE_BROTLI_BUILD` to include Google
Brotli alongside Brutli and rust-brotli.

```sh
bash scripts/encoder-rss.sh 9 benches/fixtures/real/ShareTechMono-Regular.ttf
GOOGLE_BROTLI_BUILD="$PWD/google-brotli/build" \
  bash scripts/encoder-rss.sh 11 google-brotli/tests/testdata/bb.binast
```

The script uses generic mode and `WBITS=22`. It reports compressed bytes
and validates each stream after measurement. Peak RSS includes input, output
and process overhead, not just heap allocations. Compare maximum resident
set size in bytes on macOS or KiB on Linux. Use Divan for throughput: the
script also times file I/O and startup.

## License

Brutli is [MIT licensed](LICENSE). The RFC 7932 static dictionary and code
derived from [Google Brotli](https://github.com/google/brotli) are covered
by the [Brotli Authors’ MIT notice](LICENSE-BROTLI). Test and benchmark
[fixtures](benches/fixtures/real/README.md) retain their respective licenses.
