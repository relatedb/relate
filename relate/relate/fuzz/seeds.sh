#!/usr/bin/env bash
# Seed corpora for the open-path fuzz targets: the real files of the golden
# stores (testdata/stores), one directory per target under OUT.
#   seeds.sh [OUT]   (default: ./seeds)
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
stores="$here/../../../testdata/stores"
out=${1:-$here/seeds}
rm -rf "$out"
mk() { mkdir -p "$out/$1"; }
copy() { # target pattern-dir name-glob
  local target=$1 dir=$2 glob=$3 n=0
  while IFS= read -r f; do
    cp "$f" "$out/$target/$(printf '%03d' "$n")-$(basename "$f")"; n=$((n + 1))
  done < <(find "$stores" -path "$dir" -name "$glob" -type f | sort)
}
for t in bundle wal_segment manifest parquet_shard graph_json relate_yaml vault_md; do mk "$t"; done
copy bundle '*' '*.rl'
copy bundle '*' '*.cl'
copy wal_segment '*/wal/*' '*.log'
copy manifest '*' 'manifest.json'
copy parquet_shard '*' '*.parquet'
copy graph_json '*/json/*' 'graph.json'
copy vault_md '*/markdown/*' '*.md'
printf 'version: 1\n' > "$out/relate_yaml/000-minimal.yaml"
printf 'version: 1\npreview: [ontology]\nfolder:\n  exclude: ["tmp/**"]\n' > "$out/relate_yaml/001-preview-exclude.yaml"
printf 'version: 1\nfolder:\n  codec: lines\n' > "$out/relate_yaml/002-codec.yaml"
for t in "$out"/*; do printf '%-14s %s files\n' "$(basename "$t")" "$(find "$t" -type f | wc -l | tr -d ' ')"; done
