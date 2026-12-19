# brutli

Brutli compresses and decompresses [Brotli (RFC 7932)](https://www.rfc-editor.org/rfc/rfc7932)
streams in native Rust. It requires Rust 1.98 or newer and `std`, with no
runtime dependencies or C library.

**Experimental and unpublished.** The API may change. Brutli isn't ready for
production use. It doesn't implement RFC 9841 or aim for source compatibility
with `rust-brotli`.

## Quick start

Add the Git dependency to `Cargo.toml`:

```toml
[dependencies]
brutli = { git = "https://github.com/nijaru/brutli" }
```

For a complete buffer, `decompress` requires an output limit in bytes. It
rejects truncated streams and any trailing bytes after the first stream.

```rust
fn main() -> Result<(), brutli::DecodeError> {
    let message = b"Hello, Brotli!";
    let wire = brutli::compress(message);
    let decoded = brutli::decompress(&wire, 1024)?;
    assert_eq!(decoded, message);
    Ok(())
}
```

## Reading one stream from a larger message

Use `DecoderReader` with a `BufRead` source. Unlike `decompress`, it stops
at the end of the first stream and leaves the next bytes in the buffered
reader. Recover that reader with `into_inner`.

```rust
use brutli::{DecoderLimits, DecoderReader};
use std::io::{self, Read};

fn main() -> io::Result<()> {
    let mut wire = brutli::compress(b"first message");
    wire.extend_from_slice(b"next message");

    let limits = DecoderLimits {
        max_output_size: 16 * 1024 * 1024,
        max_window_bits: 22,
    };
    let mut reader = DecoderReader::with_limits(wire.as_slice(), limits);
    let mut decoded = Vec::new();
    reader.read_to_end(&mut decoded)?;
    assert_eq!(decoded, b"first message");
    assert_eq!(reader.into_inner(), b"next message");
    Ok(())
}
```

The same limits work with `decompress_with_limits` and `Decoder::with_limits`.
Here, 16 MiB bounds decoded output across all calls. The decoder rejects a
stream requesting a window larger than 22 bits, even if its output is small.
A 22-bit window allows up to 4 MiB of history.

`Decoder::new` and `DecoderReader::new` leave output unbounded. For untrusted
input, set limits and budget separately for decoding tables, caller buffers,
concurrent streams and CPU time. For length-delimited frames, also check the
compressed length and require the stream to end at the frame boundary. The
[`DecoderReader` example](src/reader.rs) shows how to use `Read::take` for
this. Set I/O deadlines on the underlying transport.

## Choosing encoder settings

`compress` defaults to quality 5, a 22-bit window and generic mode. Use
`compress_with_quality` to change just the quality, or set all three options:

```rust
use brutli::{EncoderMode, EncoderOptions, compress_with_options};

fn main() -> Result<(), brutli::EncodeError> {
    let options = EncoderOptions {
        quality: 10,
        window_bits: 22,
        mode: EncoderMode::Generic,
    };
    let wire = compress_with_options(b"Hello, Brotli!", options)?;
    println!("{} compressed bytes", wire.len());
    Ok(())
}
```

Window sizes range from 10 to 24 bits. Higher quality generally trades
encoding time and memory for smaller output. Compare both on your own data.

| Quality | Search strategy |
| --- | --- |
| 0–1 | Search each fragment independently. |
| 2–9 | Parse greedily, widening the search at qualities 6–9. |
| 10–11 | Compare alternative command sequences and adapt literal trees to the input. Quality 11 refines the parse with a wider search. |

`EncoderMode::Font` changes distance coding at quality 4 and above.
`Text` and `Generic` currently use the same settings.

## Incremental encoding and decoding

Use `Encoder` or `Decoder` when you control the input and output buffers.
Both report `Progress`. After each successful call, advance the input by
`consumed` and use only the first `produced` output bytes. **Input may be
partially consumed**, even when encoding.

| Status | Next step |
| --- | --- |
| `NeedInput` | Supply more input, or call `finish` at EOF. |
| `NeedOutput` | Provide fresh output space and resubmit the unconsumed input. If already finishing, call `finish` again. |
| `Done` | Stop. Any unconsumed decoder input belongs to the caller. |

Once the encoder has consumed all input, call `finish` until `Done`. The
first call closes input even if output is still queued. See the
[streaming encoder example](src/lib.rs) for a complete loop.

Decoding can reach `Done` before EOF. Otherwise call `finish` at EOF so the
decoder can report truncation. Decode errors are terminal. Discard output
from a failed call; `Decoder::total_output` counts only successful calls.

## Validation

```sh
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
```

The test suite includes reference differential tests, malformed and truncated
input cases, history-window wrap tests, and encoder interoperability checks. A
C CLI round-trip test runs when the `brotli` executable is installed; CI
builds Google Brotli 1.2.1. See the [release checks](DESIGN.md#release-checks)
for the extended streaming matrix, interoperability campaign and fuzz workflow.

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
