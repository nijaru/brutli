# Brutli design

Brutli aims to make native Rust competitive with the best Brotli codecs. For
RFC 7932, the targets are faster decoding of the same streams and smaller
encoded output at a given throughput. Google Brotli and rust-brotli are
baselines, not architectures to reproduce. RFC 9841 is out of scope for now.

## How to judge a change

Compare complete operations on the same machine, with the same build settings
and inputs. Repeat measurements and report variation. Keep the reference
revisions, corpus, window, quality and buffer sizes with the results. Use the
[benchmark workflow](.github/workflows/benchmark.yml) for the latest stable Google Brotli build and the exact revisions used in each run.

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

Keep the codec independent of I/O. A specialized fast path is worthwhile when
it improves measured performance and agrees with the general path at buffer
boundaries. Never retain caller slices across calls. Preserve progress counts,
stream termination and any unconsumed bytes.

A decoder waiting for input has not seen a truncated stream until the caller
signals EOF. Failures are terminal. Enforce configured output and window limits
before exceeding them. Validate sizes, trees, distances and dictionary references
before using them. Test overlapping copies and history wraparound independently
of the optimized implementation.

When an encoder discards a candidate, only state the decoder can reconstruct
from the chosen representation may carry forward. For example, storing a block
preserves its bytes for later matches but must undo speculative distance updates.

## Dependencies and SIMD

Brutli owns the codec algorithms. Use crates when their benefits in correctness,
performance or maintainability justify their build time, binary size, transitive
dependencies and platform requirements. Keep implementation choices out of the
public API.

For SIMD on stable Rust, try [`fearless_simd`](https://docs.rs/fearless_simd/)
first. Compare it with optimized scalar Rust on the target CPUs. Use
architecture-specific intrinsics when a measured advantage justifies maintaining
separate implementations.

## Evidence required for optimization

Start with safe Rust and keep the public API safe. Use profiles to justify
unsafe code or SIMD. First check whether the work can be removed or expressed
efficiently in safe code. Isolate unsafe operations, document their invariants
with `SAFETY` comments and keep a portable path for unsupported CPUs. Exercise
optimized paths in differential tests and fuzzing.

Check both directions against independent codecs. Self-round-trips can hide
matching bugs. Cover quality and window settings, arbitrary buffer splits,
malformed streams, truncation and resource limits. Keep externally sourced
corpora out of the package unless redistribution rights are clear.

Before publication, verify the incremental and one-shot APIs, I/O adapters,
error and limit semantics, and minimum supported Rust version. Fuzzing and
adversarial corpus tests are release requirements.
