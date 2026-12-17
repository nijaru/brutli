# brutli

Brutli is a native Rust implementation of RFC 7932.
The [design goal](DESIGN.md) is to compete with the fastest Brotli decoders
and compress to fewer bytes at comparable speeds.

**Status:** the decoder is functional and the encoder supports qualities
`0..=11` with compressed and stored streams. The encoder is still under
compatibility and corpus validation. Brutli is not ready for production use,
does not implement RFC 9841, and does not aim for API compatibility with
`rust-brotli`.

## Install

The crate is not published. Depend on the Git repository (or a local path):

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

let mut decoder = Decoder::with_limits(Some(16 * 1024 * 1024), 22);
let mut output = [0_u8; 8192];
let progress = decoder.process(&compressed, &mut output)?;
```

`Decoder::with_output_limit` and `Decoder::with_max_window_bits` configure one
limit at a time. The window limit is checked before history growth. Decode
errors are terminal; create a new decoder for another stream.

`DecoderReader<R>` implements `std::io::Read` for `R: BufRead`. It stops at the
end of the first Brotli stream and preserves buffered trailing bytes:

```rust
use std::io::{Cursor, Read};

let decoder = brutli::Decoder::with_output_limit(16 * 1024 * 1024);
let mut reader = brutli::DecoderReader::with_decoder(Cursor::new(&compressed), decoder);
let mut decoded = Vec::new();
reader.read_to_end(&mut decoded)?;
```

`Decoder::new` and `DecoderReader::new` leave decoded output unbounded. Use a
configured decoder for untrusted input.

## Encoding

The default one-shot encoder uses quality 5 and `WBITS=22`:

```rust
let compressed = brutli::compress(b"Brotli data");
let compressed = brutli::compress_with_quality(b"Brotli data", 9)?;
```

`compress_with_options` accepts `EncoderOptions`:

```rust
use brutli::{EncoderMode, EncoderOptions, compress_with_options};

let compressed = compress_with_options(
    b"Brotli data",
    EncoderOptions {
        quality: 9,
        window_bits: 22,
        mode: EncoderMode::Generic,
    },
)?;
```

For streaming, `Encoder::process` consumes the full input slice and buffers
encoded bytes that don't fit in the output slice. Use small input chunks and
drain pending output with empty input on `NeedOutput` to limit buffering.
Call `finish` until it returns `Done`. `EncoderOptions` validates quality
and window bits (`10..=24`).

Qualities 5–9 share a greedy parser. Qualities 10 and 11 use a bounded
shortest-path search and group literal contexts by the bytes left after
matching. Quality 11 uses those symbol costs in a wider second search.
When literal frequencies change across the input, both qualities also try
switching trees between regions. The encoder compares actual bit counts,
including headers, before choosing a parse. These settings trade speed and
memory for smaller output.

`EncoderMode::Font` selects Brotli's font distance parameters; other modes
currently share the generic encoder path.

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

The encode benchmark reports compressed sizes and throughput at qualities 1
and 5. With `current-google-reference`, the decode benchmark also compares
decoders on identical rust-brotli streams at qualities 5 and 11. These cases
and the separate `corpus` encoder benchmark (qualities 5, 10 and 11) read
files from a Google Brotli checkout at `google-brotli/`. The [benchmark workflow](.github/workflows/benchmark.yml)
resolves the latest stable Google Brotli release once per run, then builds and
links that commit with `current-google-reference`. The logs identify the Google
and Rust reference versions and source revisions. On Linux,
`scripts/profile-decode.sh` profiles the decoder, with an optional Google
comparator via `GOOGLE_BROTLI_BUILD`.

## License

MIT
