# Building and checking an atlas

An atlas covers one month: the dumps of that month go in, and a folder of files comes out. The build runs on one machine, holds no keys and publishes nothing. In December 2026 a full build took a little under an hour on 18 cores, with a peak of 14 GB of memory. It used about 27 GB of disk: 11 GB for the atlas and the rest for temporary files, which it deletes.

Rust comes from `rust-toolchain.toml`. The scripts need `psql`, `curl`, `python3` and `zstd`.

## What goes in

| Source | What for | Licence | From |
|---|---|---|---|
| MusicBrainz core dump, `mbdump.tar.bz2` | Albums, people, IDs | CC0 | [The mirror](#the-mirror), and Parquet copies of 21 tables |
| Discogs monthly dump | Credits, masters, releases | CC0 | [data.discogs.com](https://data.discogs.com/), and the mirror |
| Links between the two | Which album is which entry | CC0; the verdicts are under this repository's licence | The mirror, and `curation/code-links/verdicts.tsv` |
| MusicBrainz CD stubs | Titles for unknown discs | CC0 | [MetaBrainz's full export](https://data.metabrainz.org/pub/musicbrainz/data/fullexport/) |
| Wikidata | Artists' IDs, and the names of their pictures on Commons and articles on Wikipedia | CC0 | [QLever](https://qlever.dev/) |
| AcousticBrainz | Tempo, key, loudness (`layer2/acousticbrainz`) | CC0 | MetaBrainz's last dump, of 2022 |
| Muziekweb | Genres and performers (`layer2/muziekweb`) | ODC-By 1.0 | [RiverBench](https://w3id.org/riverbench/datasets/muziekweb/dev) |

`scripts/fetch-inputs.sh` downloads everything but Wikidata's part and the mirror's. The Discogs dump of a month comes out in its first days, and it is the largest file, 11 GB.

```bash
scripts/fetch-inputs.sh ~/atlas/inputs-2026-12 2026-12 20261216-002810
scripts/fetch-wikidata.py ~/atlas/inputs-2026-12
scripts/pack-acousticbrainz.py ~/atlas/inputs-2026-12
```

**Take a new folder for every month,** since a file that is there already is not fetched again. The Parquet copies are fetched at one revision, December's unless `ATLAS_PARQUET_REVISION` names another. Set it to [the one](https://huggingface.co/datasets/tompipe/musicbrainz/commits/main) that belongs to the month. Only `ab/` can be copied from month to month, since AcousticBrainz's dump is finished.

Every request goes out with a generic `User-Agent`. Set `ATLAS_USER_AGENT` to say who you are.

`census.json` of a build has the SHA-256 of every file it read and four marks of the mirror's state. The same inputs give the same atlas, but for the time in `manifest.json`, which `--created-at-unix` can fix.

### The mirror

The compiler reads most of MusicBrainz and part of Discogs from a PostgreSQL database, through `psql` and the usual variables (`PGHOST`, `PGPORT`, `PGDATABASE`, `PGUSER`, `PGPASSWORD`, `PGSSLMODE`, `PGSSLROOTCERT`). It only reads, one query at a time. Three of the queries set `work_mem` to 1 GB for themselves, to hash the recordings, and the server should have a few GB free for that. This repository does not load that database. It has three schemas:

- **`mb`** has the tables of [MusicBrainz's schema](https://musicbrainz.org/doc/MusicBrainz_Database/Schema) under their own names and columns, from the core dump of the same month. The derived dump is not needed, and [must not be read](schema.md#61-layer-1-cc0-10-and-portraits). One table is made from the others, the track lengths of each disc in order, without data tracks and hidden tracks before the first:

  ```sql
  CREATE TABLE mb.medium_sig AS
  SELECT m.id AS medium_id, m.release AS release_id, count(*)::int AS track_count,
         array_agg(t.length ORDER BY t.position) AS durations_ms
  FROM mb.medium m JOIN mb.track t ON t.medium = m.id
  WHERE t.position > 0 AND NOT t.is_data_track
  GROUP BY m.id, m.release;
  ```

- **`discogs`** has the monthly dump as tables:

  | Table | Columns |
  |---|---|
  | `artist` | `id`, `name` |
  | `master` | `id`, `main_release_id`, `title`, `year`, `genres[]`, `styles[]`, `artist_ids[]`, `artist_names[]` |
  | `release` | `id`, `master_id`, `title`, `released`, `year`, `country`, `track_count`, `genres[]`, `styles[]`, `artist_ids[]`, `artist_names[]` |
  | `release_track` | `release_id`, `seq`, `position`, `title`, `duration_s` |
  | `release_credit` | `release_id`, `track_pos`, `artist_id`, `artist_name`, `role` |
  | `release_identifier` | `release_id`, `id_type`, `value`, `norm_barcode` |
  | `release_label` | `release_id`, `label_name`, `catno` |

- **`crosswalk`** has what ties the two together: a URL that somebody added in MusicBrainz, or a barcode or catalogue number that both have. `in_dump` says that the Discogs side is in this month's dump.

  | Table | Columns |
  |---|---|
  | `artist_mb_discogs` | `mb_artist_id`, `mb_artist_gid`, `discogs_artist_id`, `in_dump` |
  | `release_mb_discogs` | `mb_release_id`, `mb_release_gid`, `discogs_release_id`, `by_url`, `by_barcode`, `by_catno`, `in_dump`, `same_title` |
  | `release_group_mb_discogs` | `mb_release_group_id`, `mb_release_group_gid`, `discogs_master_id`, `by_url`, `by_release_url`, `by_barcode`, `by_catno`, `release_pairs`, `in_dump` |

## Building

```bash
export PGHOST=… PGDATABASE=… PGUSER=…
ATLAS_INPUTS=~/atlas/inputs-2026-12 ATLAS_OUT=~/atlas/2026-12 ATLAS_LINK_LOG=~/atlas/2026-12.links.tsv \
  scripts/build.sh 2026-12
```

The script builds the compiler, compiles all namespaces, and verifies the result. The atlas needs an empty folder and the link log a new file: neither is ever overwritten. The head of `scripts/build.sh` lists its settings. It stops if the disk runs low, by what `df` counts as free. macOS may clear purgeable space only when some 14 GB are left, so set `ATLAS_MIN_FREE_GB` well below that there. `atlas-compiler compile --help` has every option of the compiler.

The atlas is in `$ATLAS_OUT/v1`. Beside `manifest.json` and the namespaces, the folder of the generation has files that no reader fetches:

| File | What it says |
|---|---|
| `census.json` | Inputs, sizes, the longest lists, what was cut, and whether the build may be published |
| `atlas_credits_telemetry.json` | How large the credits are, and how the links came about |
| `new_links.tsv` | [Links made without a reader](../curation/missing-links/README.md) |
| `refused_code_links.tsv`, `code_links_to_read.tsv` | [Links to read by hand](../curation/code-links/README.md) |
| `gen_blobs.txt` | Every blob this generation refers to, for cleaning up after older ones |

If a limit is too close, the build ends without a `manifest.json` ([the census gate](schema.md#5-special-purpose-artists-parser-ceilings-emission-caps-and-census-gate)).

## Checking

```bash
atlas-reader verify ~/atlas/2026-12 --all          # every proof, blob and record; about a minute
atlas-reader verify ~/atlas/2026-12 --sample 256   # 256 shards of each namespace
atlas-reader inspect ~/atlas/2026-12 --album "m:$RELEASE_GROUP"   # or --person "a:$ARTIST"
```

**Against an older build.** `compare` goes through all records of both, prints what each namespace gained and lost as a table, and writes every difference with the fields that changed to `diffs.tsv`. With the same inputs, what is in there comes from the code.

```bash
atlas-reader compare ~/atlas/2026-11 ~/atlas/2026-12 --out-dir /tmp/compare
```

**The links.** [curation/measure](../curation/measure/README.md) draws a sample of the links to Discogs, has it read, and gives the share of wrong ones.

**How much a month changes.** `bench-churn` puts together the albums of two months that have Discogs credits, and counts which albums and which pages of people differ. It needs the link log of a build, which says which album has its credits from which entry.

```bash
atlas-compiler bench-churn --old-xml discogs_20261101_releases.xml.gz --new-xml discogs_20261201_releases.xml.gz \
  --link-log ~/atlas/2026-12.links.tsv --use-pg --wikidata ~/atlas/inputs-2026-12/wikidata/wikidata_music_entities_all.tsv --out churn.json
```

**Finding albums.** `bench-pristine` and `bench-absent` look up a set of folders whose album is known, the second also with that album hidden, to see what is found and what is mistaken for it. `--folders` is a JSON list, and `--discids` has the disc IDs of a folder under its place in that list:

```json
[{"artist": "Example Band", "album": "Example Album", "n_tracks": 3, "durations_ms": [201000, 187000, 240000],
  "barcodes": ["0012345678905"], "known_rg": "11111111-2222-3333-4444-555555555555"}]
```

```json
{"0": {"discs": [{"disc_id": "AAECAwQFBgcICQoLDA0ODxAREhM-", "audio_exact": true}], "cue_barcodes": []}}
```
