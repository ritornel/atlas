#!/usr/bin/env bash
# Builds the atlas of one month and verifies it. docs/BUILDING.md says what it needs.
#
#   ATLAS_INPUTS=… ATLAS_OUT=… scripts/build.sh 2026-12 [namespaces]
#
# ATLAS_INPUTS       the folder that scripts/fetch-inputs.sh filled
# ATLAS_OUT          where the atlas goes, a folder that is new or empty
# ATLAS_WORK         temporary files (default: $ATLAS_OUT.work)
# ATLAS_PSQL         the psql to read the mirror with (default: psql)
# ATLAS_MIN_FREE_GB  stop when the disk has less than this free (default: 20)
# ATLAS_LINK_LOG     also list which album got what from which Discogs entry
set -euo pipefail
cd "$(dirname "$0")/.."

generation=${1:?which month, such as 2026-12}
namespaces=${2:-all}
: "${ATLAS_INPUTS:?}" "${ATLAS_OUT:?}"
work=${ATLAS_WORK:-$ATLAS_OUT.work}
min_free=${ATLAS_MIN_FREE_GB:-20}
month=${generation:0:7}
dump=${month/-/}01
in=$ATLAS_INPUTS

if [ -e "$ATLAS_OUT" ] && [ -n "$(ls -A "$ATLAS_OUT")" ]; then
  echo "$ATLAS_OUT is not empty" >&2
  exit 1
fi

cargo build --locked --release --bin atlas-compiler --bin atlas-reader
target=$(cargo metadata --locked --no-deps --format-version 1 |
  python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')

mkdir -p "$ATLAS_OUT" "$work"
# The mirror is only read, and no query may hang for longer than two hours.
export PGOPTIONS="${PGOPTIONS:-} -c default_transaction_read_only=on -c statement_timeout=7200000"

nice "$target/release/atlas-compiler" compile \
  --generation "$generation" --namespaces "$namespaces" \
  --out-dir "$ATLAS_OUT" --work-dir "$work" --psql-cmd "${ATLAS_PSQL:-psql}" \
  --discogs-artists-xml "$in/discogs/discogs_${dump}_artists.xml.gz" \
  --discogs-releases-xml "$in/discogs/discogs_${dump}_releases.xml.gz" \
  --mb-parquet-dir "$in/mb_parquet" --id-inputs-dir "$in/id_inputs" \
  --wikidata-tsv "$in/wikidata/wikidata_music_entities_all.tsv" \
  --muziekweb-nt "$in/muziekweb/flat_full.nt.gz" \
  --acousticbrainz-rows "$in/ab/ab_core_rows_27b.bin.zst" \
  --code-link-verdicts curation/code-links/verdicts.tsv \
  >/dev/null & # what it prints is in census.json, too
compiler=$!
trap 'kill "$compiler" 2>/dev/null || true' EXIT

while kill -0 "$compiler" 2>/dev/null; do
  free=$(df -Pk "$ATLAS_OUT" | awk 'END { print int($4 / 1000000) }')
  if [ "$free" -lt "$min_free" ]; then
    echo "stopped: only $free GB free" >&2
    exit 1
  fi
  sleep 5
done
wait "$compiler"
trap - EXIT

rmdir "$work" # the compiler has emptied it
"$target/release/atlas-reader" verify "$ATLAS_OUT" --gen "$generation" --all
