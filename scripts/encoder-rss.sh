#!/usr/bin/env bash
# Measure the corpus harness directly, not Cargo or the validation decoder.
set -euo pipefail
if [[ $# != 2 ]]; then
  echo "usage: bash scripts/encoder-rss.sh QUALITY FILE" >&2
  exit 2
fi
quality=$1
input=$2
case $(uname -s) in
  Darwin) timer=(/usr/bin/time -l) ;;
  Linux) timer=(/usr/bin/time -f 'peak RSS: %M KiB') ;;
  *) echo 'requires macOS or Linux with GNU time' >&2; exit 2 ;;
esac
encoders=(brutli rust-brotli)
features=''
if [[ -n ${GOOGLE_BROTLI_BUILD:-} ]]; then
  export RUSTFLAGS="${RUSTFLAGS:-} -L native=$GOOGLE_BROTLI_BUILD -l static=brotlienc -l static=brotlicommon -l m"
  features=current-google-reference
  encoders+=(google)
fi
bench=$(cargo build --release --bench corpus --features "$features" --message-format=json |
  jq -er 'select(.target.name == "corpus" and .executable != null) | .executable')
stream=$(mktemp)
trap 'rm -f "$stream"' EXIT
for encoder in "${encoders[@]}"; do
  echo "$encoder q$quality WBITS=22: $input" >&2
  "${timer[@]}" "$bench" --encode-file "$encoder" "$quality" "$input" > "$stream"
  brotli -dc < "$stream" | cmp - "$input"
  echo "$encoder: $(wc -c < "$stream") bytes"
done
