#!/usr/bin/env bash
set -euo pipefail

if [[ "$(uname -s)" != "Linux" ]]; then
  echo "error: this profiling helper requires Linux perf" >&2
  exit 1
fi

for tool in perf jq; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "error: $tool is not installed or not on PATH" >&2
    exit 1
  fi
done

PERF_RUNS="${PERF_RUNS:-5}"
SAMPLE_COUNT="${SAMPLE_COUNT:-10}"
PROFILE_CPU="${PROFILE_CPU:-}"

# Hybrid Intel hosts expose the performance-core PMU as cpu_core. Pinning the
# benchmark to one of those CPUs avoids mixing P-core and E-core counters.
if [[ -z "${PROFILE_CPU}" && -r /sys/bus/event_source/devices/cpu_core/cpus ]]; then
  cpu_list="$(cat /sys/bus/event_source/devices/cpu_core/cpus)"
  PROFILE_CPU="$(printf '%s\n' "${cpu_list}" | sed 's/,.*//; s/-.*//')"
fi

runner=()
if [[ -n "${PROFILE_CPU}" ]]; then
  if ! command -v taskset >/dev/null 2>&1; then
    echo "error: PROFILE_CPU is set but taskset is not installed" >&2
    exit 1
  fi
  runner=(taskset -c "${PROFILE_CPU}")
  echo "profiling on CPU ${PROFILE_CPU}"
else
  echo "profiling without CPU pinning"
fi

GOOGLE_BROTLI_BUILD="${GOOGLE_BROTLI_BUILD:-}"
bench_args=(--bench decode --no-run --message-format=json-render-diagnostics)
if [[ -n "${GOOGLE_BROTLI_BUILD}" ]]; then
  bench_args+=(--features current-google-reference)
  export RUSTFLAGS="${RUSTFLAGS:-} -L native=${GOOGLE_BROTLI_BUILD} -l static=brotlidec -l static=brotlienc -l static=brotlicommon -l m"
  cases=(corpus::{alice_q5,binast_q11,binast_6m_q11,maps_q11}::{from_rust,from_google})
  SAMPLE_SIZE="${SAMPLE_SIZE:-100}"
  RECORD_SAMPLE_SIZE="${RECORD_SAMPLE_SIZE:-500}"
else
  echo "GOOGLE_BROTLI_BUILD is not set; profiling synthetic cases only"
  cases=(binary literals repetitive text)
  SAMPLE_SIZE="${SAMPLE_SIZE:-1000}"
  RECORD_SAMPLE_SIZE="${RECORD_SAMPLE_SIZE:-20000}"
fi

# Use the artifact from this build, not a stale binary with different flags.
bench_binary="$(cargo bench "${bench_args[@]}" |
  jq -r 'select(.reason == "compiler-artifact" and .target.name == "decode" and .executable != null) | .executable')"

if [[ -z "${bench_binary}" ]]; then
  echo "error: could not locate the compiled decode benchmark" >&2
  exit 1
fi

events="cycles,instructions,branches,branch-misses,cache-references,cache-misses"

run_stat() {
  local filter="$1"
  echo
  echo "== ${filter} =="
  perf stat \
    -r "${PERF_RUNS}" \
    -e "${events}" \
    -- "${runner[@]}" "${bench_binary}" \
    --bench \
    "${filter}" \
    --sample-count "${SAMPLE_COUNT}" \
    --sample-size "${SAMPLE_SIZE}"
}

record_case() {
  local case_name="$1"
  local data_file="perf-brutli-${case_name}.data"
  local report_file="perf-brutli-${case_name}.txt"

  echo
  echo "== recording ${case_name}::brutli_direct =="
  perf record \
    -F 999 \
    -g \
    --call-graph dwarf \
    -o "${data_file}" \
    -- "${runner[@]}" "${bench_binary}" \
    --bench \
    "${case_name}::brutli_direct$" \
    --sample-count "${SAMPLE_COUNT}" \
    --sample-size "${RECORD_SAMPLE_SIZE}"

  perf report \
    --stdio \
    --no-children \
    -i "${data_file}" \
    > "${report_file}"

  echo "wrote ${data_file}"
  echo "wrote ${report_file}"
}

for case_name in "${cases[@]}"; do
  run_stat "${case_name}::brutli_direct$"
  if [[ -n "${GOOGLE_BROTLI_BUILD}" ]]; then
    run_stat "${case_name}::google_brotli_direct$"
  fi
  run_stat "${case_name}::rust_brotli_direct$"
done

for case_name in "${cases[@]}"; do
  record_case "${case_name}"
done
