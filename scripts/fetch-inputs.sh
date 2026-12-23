#!/usr/bin/env bash
# Downloads the files a build reads, except Wikidata's (scripts/fetch-wikidata.py) and what
# comes from the mirror. A file that is there already is kept, and one that was cut off is
# continued. docs/BUILDING.md has the sources and their licences.
#
#   scripts/fetch-inputs.sh INPUTS_DIR 2026-12 MUSICBRAINZ_EXPORT [discogs|musicbrainz|muziekweb|acousticbrainz]…
#
# MUSICBRAINZ_EXPORT is a folder of https://data.metabrainz.org/pub/musicbrainz/data/fullexport/
# such as 20261216-002810. Only the CD stubs are taken from it.
set -euo pipefail

in=${1:?the folder to fill}
month=${2:?which month, such as 2026-12}
export_id=${3:?which MusicBrainz export, such as 20261216-002810}
shift 3
[ $# -gt 0 ] || set -- discogs musicbrainz muziekweb acousticbrainz

agent=${ATLAS_USER_AGENT:-Mozilla/5.0 (compatible; dataset-fetch/1.0)}
metabrainz=https://data.metabrainz.org/pub/musicbrainz
# The monthly Parquet copy of MusicBrainz's core tables, at the revision of December 2026.
parquet=https://huggingface.co/datasets/tompipe/musicbrainz/resolve/${ATLAS_PARQUET_REVISION:-f35b8d294f8a991db9b1f0d2493a0e2cf720a7bb}/data

get() { # get URL FILE
  if [ -s "$2" ]; then
    echo "have $2"
    return
  fi
  mkdir -p "$(dirname "$2")"
  curl --fail --silent --show-error --location --retry 8 --retry-delay 20 --retry-all-errors \
    --continue-at - --user-agent "$agent" --output "$2.part" "$1"
  mv "$2.part" "$2"
  echo "got $2"
}

for source in "$@"; do
  case $source in
  discogs)
    for kind in artists releases; do
      file=discogs_${month/-/}01_$kind.xml.gz
      get "https://data.discogs.com/?download=data%2F${month%-*}%2F$file" "$in/discogs/$file"
    done
    ;;
  musicbrainz)
    for table in cdtoc medium_cdtoc artist_gid_redirect release_gid_redirect \
      release_group_gid_redirect recording_gid_redirect; do
      get "$parquet/$table/$table-00000.parquet" "$in/id_inputs/$table/$table-00000.parquet"
    done
    for table in place l_place_recording l_place_release l_artist_artist l_work_work \
      l_recording_recording l_genre_genre l_genre_url series l_release_group_series \
      l_release_series iswc artist_isni artist_ipi instrument; do
      get "$parquet/$table/$table-00000.parquet" "$in/mb_parquet/$table.parquet"
    done
    get "$metabrainz/data/fullexport/$export_id/mbdump-cdstubs.tar.bz2" \
      "$in/id_inputs/mbdump-cdstubs.tar.bz2"
    ;;
  muziekweb)
    get https://w3id.org/riverbench/datasets/muziekweb/dev/files/flat_full.nt.gz \
      "$in/muziekweb/flat_full.nt.gz"
    ;;
  acousticbrainz)
    # A finished dump of 2022. scripts/pack-acousticbrainz.py makes the file a build reads.
    dump=acousticbrainz-lowlevel-features-20220623
    get "$metabrainz/acousticbrainz/dumps/$dump/sha256sums" "$in/ab/sha256sums"
    for kind in rhythm tonal lowlevel; do
      get "$metabrainz/acousticbrainz/dumps/$dump/$dump-$kind.tar.zst" "$in/ab/$dump-$kind.tar.zst"
    done
    (cd "$in/ab" && shasum -a 256 -c sha256sums)
    ;;
  *)
    echo "no such source: $source" >&2
    exit 1
    ;;
  esac
done
