#!/usr/bin/env bash
set -euo pipefail

printf 'google/brotli %s %s\n' "${GOOGLE_TAG:-local}" "$(git -C google-brotli rev-parse HEAD)"
for manifest in Cargo.toml encoder-baseline/Cargo.toml; do
    [[ -f "$manifest" ]] || continue
    echo "$manifest"
    cargo metadata --format-version 1 --manifest-path "$manifest" |
        jq -r '.packages[] | select(.name == "brotli" or .name == "brotli-decompressor") |
               [.name, .version, .manifest_path] | @tsv' |
        while IFS=$'\t' read -r name version path; do
            revision=$(jq -r .git.sha1 "${path%/*}/.cargo_vcs_info.json" 2>/dev/null || echo unavailable)
            printf '%s %s %s\n' "$name" "$version" "$revision"
        done
done
