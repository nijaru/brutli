# Brutli design

Brutli targets RFC 7932 in native Rust. Evaluate changes against the previous
Brutli revision, balancing throughput, compressed size, peak memory and
maintainability. Google Brotli and rust-brotli provide comparisons, not
performance thresholds. RFC 9841 is out of scope for now.

## How to judge a change

Compare complete operations on the same machine, with the same build settings
and inputs. Repeat measurements and report variation. Keep the reference
revisions, corpus, window, quality and buffer sizes with the results. Use the
[benchmark workflow](.github/workflows/benchmark.yml) to resolve and record
the stable references. Use held-out inputs before accepting a corpus win.

- **Encode:** report compressed bytes alongside throughput. Quality numbers
  select implementation-specific strategies. Compare several settings before
  claiming an advantage at equivalent size or speed. Byte equality with a
  reference encoder is not a compatibility requirement.
- **Decode:** feed each implementation identical compressed bytes. Compare
  direct buffers separately from allocating helpers and I/O adapters. Include
  streams with varied literals, short copies and dictionary references; a
  repeated sentence mostly measures long copies.
- **Workloads:** use real files as well as generated cases that isolate a cost.
  Check small-input latency, allocations and peak memory when changing setup,
  tables or buffering. A kernel win needs an end-to-end check.

## Boundaries worth preserving

Target RFC 7932 wire compatibility, not source compatibility with another
crate. Keep one native streaming contract: both directions report consumed
and produced bytes and the next resource needed. Drain queued encoded bytes
before accepting another chunk so memory does not grow with a slow sink.

Keep the codec independent of I/O. Never retain caller slices across calls.
Fast paths must preserve progress counts, unconsumed input and output bytes
beyond the reported prefix.

A decoder waiting for input has not seen a truncated stream until the caller
signals EOF. Failures are terminal. Enforce configured output and window limits
before exceeding them. Validate sizes, trees, distances and dictionary references
before using them. Test overlapping copies and history wraparound independently
of the optimized implementation.

When an encoder discards a candidate, only state the decoder can reconstruct
from the chosen representation may carry forward. For example, storing a block
preserves its bytes for later matches but must undo speculative distance updates.

Compare serialized candidates including tree and switch overhead. Regional
tree switches count literals, not source bytes: changing the parse moves those
boundaries. The high-quality parser therefore uses global context prices and
chooses regional trees after parsing.

Q11 may [replay matches](src/encode/optimal/discovery.rs) across passes.
Reuse only candidates a fresh wider search would find, never the chosen
commands or their prices. Fall back to a fresh search if the passes could
visit different positions or recording would exceed the memory budget.

## Dependencies and SIMD

Brutli owns the codec algorithms. Use crates when their benefits in correctness,
performance or maintainability justify their build time, binary size, transitive
dependencies and platform requirements. Keep implementation choices out of the
public API.

Start with safe, portable Rust and keep the public API safe. Profile before
adding unsafe code or SIMD. For stable SIMD, try
[`fearless_simd`](https://docs.rs/fearless_simd/) first. Measure against
optimized scalar code on the target CPUs before maintaining separate paths.
Document unsafe invariants with `SAFETY` comments and retain a portable fallback.

## Verification

Check both directions against independent codecs. Self-round-trips can hide
matching bugs. Cover quality and window settings, arbitrary buffer splits,
malformed streams, truncation and resource limits. Keep externally sourced
corpora out of the package unless redistribution rights are clear.

### Release checks

- Check [CI](.github/workflows/ci.yml) on the candidate commit. It covers
  the minimum Rust version, stable Linux tests with a pinned Google CLI,
  and the full quality/window/mode matrix. Also verify stable ARM64 and
  x86-64; one hosted runner doesn't cover both architectures.
- Run the [fuzz workflow](.github/workflows/fuzz.yml) manually on that commit.
  Pushes skip Miri and the million-stream interoperability campaign. Manual
  runs include both but use the same short fuzz budgets as pushes. Only
  scheduled runs use the longer budgets. A passing interoperability campaign
  covers valid streams, not malformed input. Replay known malformed cases
  separately and resolve crashes, timeouts or unexplained disagreements
  before release.
- Compare the candidate with the previous accepted revision using the
  [benchmark suites and RSS probe](README.md#benchmarks). Record revisions,
  compiler, CPU and settings. Include the full BinAST file for q11 memory:
  the timed slices are too short to exercise the large binary search.
- From a clean checkout, inspect `cargo package --list` for missing sources
  and unintended fixtures. Check that `LICENSE` and `LICENSE-BROTLI` are
  present. Run `cargo package`, then test the extracted crate rather than
  relying on the checkout. For 0.0.1 with Cargo's default target directory:

  ```sh
  cd target/package/brutli-0.0.1
  cargo +1.98.0 check --locked --lib
  cargo test --locked --all-features
  cargo test --locked --release --test stream_matrix -- --ignored
  RUSTDOCFLAGS='-D warnings' cargo doc --locked --no-deps --all-features
  ```

Publication is disabled in `Cargo.toml`. Before publishing, update the README
installation instructions and repeat package verification on the exact
release revision.
