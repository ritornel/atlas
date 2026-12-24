# Conformance fixtures for the credits specification

Inputs, with what a conforming hub or builder gives, for [`docs/HUB-SPEC.md`](../docs/HUB-SPEC.md). Everything in them is invented: people, records and IDs, but for the MBIDs of MusicBrainz's special-purpose artists.

`cargo test -p atlas-credits` runs what is for a builder, with `normalise.json` and `validity.json`. The rest is for a hub, which this repository does not have.

## For a hub

- `normalise.json`: `[title or null, normalised]` pairs (section 4). The last two use U+1C89, a letter new in Unicode 16.0.0.
- `ratio.json`: `[a, b, ratio]` triples (section 5). Ratios are compared to within 1e-12.
- `match.json`: `[H, L, mapping from L's titles to H's, compatible]` (section 5).
- `cases.json`: whole albums, each `{name, note, discogs, musicbrainz, titles, expected, names, marks, rejected}`. `discogs` and `musicbrainz` are the two parts as JSON values, or null; `titles` the hub's raw titles. `expected` is the result: an object mapping each class code with anyone in it to `[[key, null or sorted titles], ...]`, sorted. `names` gives the printed name (section 9) of each key in it, `marks` the sorted marks (section 9: `same name`, `special`) of each key that has any, and `rejected` the parts section 12 rejects (they count as absent). Some cases are rejected for their shapes or versions.
- `validity.json`: section 12 on bytes, each `{name, kind, base64, valid}`: a part's exact bytes (base64), whether `discogs` or `musicbrainz`, and whether a hub accepts it.

How a hub shows that it conforms is up to it. `rejected` in each case says which parts section 12 rejects on their parsed shape (fields, versions, shapes, references), whether or not the hub reports them.

## For the extensions

`detail.json` holds the fixtures of section 15, apart from everything else, which stands without them:

- `builder`: cases as `builder.json`'s, built with both role detail and edition identity on.
- `hub`: whole albums as `cases.json`'s, each with `detail`: the roles section 15.5 shows, an object mapping each class code to `[[key, [[role, null or sorted titles], ...]], ...]`. People with no role, and classes with none, are left out. Some cases also hold `owned`: for each release ID, what section 15.6 shows: `status` (`row`, `no credits on file` or `unknown`), the result as `expected` has it, its `detail`, and its `marks`.

## For a builder

- `bytes.json`: section 13.10, each `{note, value, base64}`: a JSON value and the exact bytes of its encoding.
- `roles.json`: section 13.5, `[role, class code or null]` pairs: a Discogs role with its bracketed detail, and the class it has, or null for none.
- `builder.json`: section 13, each `{name, note, tables, wikidata, which, bytes}`: source tables, Wikidata pairs, which part to build, and the exact text of its bytes (UTF-8, as a JSON string), or `null` where nothing contributes and there is no part. A case with `"error": true` and no `bytes` is one the build must refuse (section 13.1).

**Source tables** (section 13.1) are an object mapping a table's name to a list of rows. Each row is an object whose values are all strings, with `""` for none; a column the table doesn't have reads as `""`. The tables and the columns a builder reads:

| Table | Columns |
|---|---|
| `discogs-release` | `id`, `master_id`, `artist_ids` (`\|`-separated) |
| `discogs-track` | `release_id`, `seq`, `position`, `title` |
| `discogs-credit` | `release_id`, `track_pos`, `artist_id`, `artist_name`, `role`, `credited_as` (optional) |
| `crosswalk-artist` | `discogs_artist_id`, `mb_artist_gid` |
| `mb-group` | `id`, `gid`, `artist_credit` |
| `mb-release` | `id`, `gid`, `release_group`, `artist_credit` (optional) |
| `mb-credit-name` | `artist_credit`, `gid` |
| `mb-track` | `release`, `medium`, `position`, `name`, `recording`, `track` (optional) |
| `mb-release-rel` | `release`, `type`, `attributes` (`\|`-separated), `artist`, `name`, `credit` |
| `mb-recording-rel` | `recording`, `type`, `attributes`, `artist`, `name`, `credit` |
| `mb-work-rel` | `work`, `type`, `attributes`, `artist`, `name`, `credit` |
| `mb-performance` | `recording`, `work` |

`wikidata` is a list of `[MBID, Discogs artist ID]` pairs. `which` names the part: `{"discogs": {"master": ID}}`, `{"discogs": {"releases": [IDs]}}` (lone releases, built together; a set, so order and repeats don't matter) or `{"musicbrainz": {"group": MBID}}`.
