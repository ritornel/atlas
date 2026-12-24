# Namespaces and records

What an atlas holds: how records are packed into shards, the namespaces and their sizes, every record's fields, the limits, and the licences of its layers. [`trust-and-envelope.md`](trust-and-envelope.md) has the layout of the files and how they are verified, and [`HUB-SPEC.md`](HUB-SPEC.md) the credits.

"Hub" is a Ritornel server that reads the atlas, and "the matcher" its rule for deciding which album a folder is. Sizes are those of the build of December 2026 (decimal MB and GB).

---

## 1. Decisions

- **Sorted length-prefixed `(key, json)` shards everywhere except `id/dur_ds/`.** A shard is a dense run of records with no offset table. A lookup scans the keys of one shard and parses only the one record that matches. How many there are differs by namespace.
- **Credits as parts per edition, not as a finished list.** `mb_p` and `dc_p` follow [`HUB-SPEC.md`](HUB-SPEC.md) with role detail, so that a hub can work out the credits for the exact track list it has. Each part has its own table of people, since sharing one saves 0.1% and a part could no longer be checked by itself. An entry that several albums share is written into each, which costs 57.61 MB and saves a fetch per album.
- **One binary index: `id/dur_ds/`.** Track lengths are fixed-width little-endian. Discs of three tracks are in it as candidates only.
- **Every candidate, and no decision.** An index returns all that compete at a stage, over the matcher's full tolerance, so that no rival stays hidden. Only the search for shifted pitch (section 4.5) can miss some.
- **Links between MusicBrainz and Discogs carry their origin.** What the compiler worked out by itself says so in `dl`, and what readers decided goes before any rule.
- **Upstream IDs only, and licences kept apart.** There are no IDs of the atlas's own. Layer 1 is for CC0 data alone, layer 2 for data that needs attribution at most, and layer 3 for CC BY-SA 4.0. Their bytes never mix.

---

## 2. Shard Payload Framing and Overflow Records

### 2.1 Sorted Length-Prefixed Stream (Zero Offset Tables)

After `RMA1` Merkle verification and bounded `zstd` decompression ([`trust-and-envelope.md`](trust-and-envelope.md), Sections 5–6), every normal shard payload is a contiguous sequence of records sorted strictly ascending by raw `key_bytes`:

```text
ShardPayload := Record*   // densely packed until exact EOF (offset == payload.len())

Record :=
  u16_le  key_len         // 1..=2048 parser ceiling (compiler emits <= 1024; see Section 5)
  [u8; key_len]  key_bytes
  u8      record_kind     // 0 = inline payload; 1 = overflow reference JSON; all other values rejected
  u32_le  body_len        // exact byte length of body_bytes
  [u8; body_len] body_bytes
```

Shard invariants enforced during scan:
- Every record MUST advance the cursor completely within `payload.len()`; trailing unread bytes are rejected.
- `record_count <= 16,384`.
- Keys MUST be strictly ascending (`prev_key < key_bytes`, rejecting unsorted or duplicate keys).
- For every inspected record (and all records in strict/test mode), verify shard assignment using recoverable error handling (never panicking on untrusted input):
  ```rust
  let hash = blake3::hash(key_bytes);
  let b = hash.as_bytes();
  let sid = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) & (n_shards - 1);
  if sid != requested_shard_id {
      return Err(AtlasError::InvalidFraming);
  }
  ```
- For JSON namespaces (`ns_id != 0x0007`), `record_kind == 0` contains one UTF-8 JSON object parsed with `serde_json::from_slice` **only when `key_bytes == target_key`**.

### 2.2 Overflow Records (`record_kind == 1`)

Any JSON record in `albums`, `people`, `id/title`, or Layer 2/3 whose raw UTF-8 JSON exceeds **`48,000` bytes** (about 20,000 of them, up to 4 MB) is replaced in the normal shard by an overflow reference (`record_kind == 1`) pointing to content-addressed blob(s) at `/v1/blobs/{blake3_hex}.zst`:

- **Single blob (`raw_bytes <= 16 MiB`, used for records `<= 1 MiB` or single-blob fetches):**
  ```json
  {"b":"7f3a...64-lowercase-hex...","n":184320}
  ```
- **Chunked pages (`raw_bytes > 1 MiB`, split into `<= 1 MiB` raw UTF-8 byte slices, max `16` pages):**
  ```json
  {"p":["a102...64hex...","c944...64hex..."],"n":1920410}
  ```

Reader rules:
- Parse the overflow stub with duplicate-key rejection and `deny_unknown_fields`, and enforce **strict XOR** between `"b"` and `"p"`: reject any stub containing both `"b"` and `"p"`, or containing neither.
- Reject any overflow reference where `n == 0` or `n > 16_777_216` (`16 MiB`).
- For chunked references, require `1 <= p.len() <= 16`. For each page, require its zstd frame content size to be present (`1 <= size <= 1_048_576`, `1 MiB`), decode independently (`window_log_max = 20`, `max_decompressed_bytes = 1 MiB`), accumulate the running total with checked arithmetic (`checked_add`) rejecting any step that exceeds `16_777_216` (`16 MiB`), verify final `sum == n`, and concatenate in order.
- Every overflow blob or page — **including local disk cache hits** — MUST pass full BLAKE3 digest verification and bounded single-frame `zstd` validation before decompression ([`trust-and-envelope.md`](trust-and-envelope.md), Section 6.1).
- Parse the reassembled UTF-8 bytes strictly as the target namespace's inline JSON object. Recursive overflow stubs are rejected unconditionally.

---

## 3. Namespaces

Namespace paths are compiled into every reader (`atlas-format`), keyed by `ns_id` (`u16`); `manifest.json` never supplies path strings. Every shard uses fixed 5-hex-digit filenames (`{sid:05x}.bin`, covering `00000`..`fffff` for `depth <= 20`, with v1 Layer 1 reaching `1ffff` at `depth = 17`).

Sizes are bytes on disk at `zstd -19`, with headers, proofs and overflow blobs.

| `ns_id` | `ns_path` | Layer / licence | Shards (`depth`) | Proof / shard | Size | Key (`key_bytes`) |
|---:|---|---|---:|---:|---:|---|
| `0x0001` | `albums` *(dict)* | L1 (`CC0`) | 131,072 (`17`) | 544 B | 6.842 GB, 11.50M albums | `m:<uuid>` / `dm:<u32>` / `dr:<u32>` |
| `0x0002` | *(reserved/retired)* | L1 (`CC0`) | — | — | *(retired, `album_extra`; a reader rejects it)* | — |
| `0x0003` | `people` *(dict)* | L1 (`CC0`) | 131,072 (`17`) | 544 B | 2.005 GB, 7.94M people | `a:<uuid>` / `da:<u32>` |
| `0x0004` | `id/discid` | L1 (`CC0`) | 4,096 (`12`) | 384 B | 0.094 GB, 1.23M disc IDs | Raw 20-byte SHA-1 TOC hash |
| `0x0005` | `id/cdstubs` | L1 (`CC0`) | 4,096 (`12`) | 384 B | 0.017 GB, 269k stubs | Raw 20-byte SHA-1 TOC hash |
| `0x0006` | `id/barcode` | L1 (`CC0`) | 4,096 (`12`) | 384 B | 0.170 GB, 5.75M barcodes | Normalized ASCII digit string |
| `0x0007` | `id/dur_ds` *(bin, `tc>=3`)* | L1 (`CC0`) | 8,192 (`13`) | 416 B | 0.227 GB, 872k cells | 10-byte binary cell `(tc: u16le, b0..b3: [u16le; 4])` |
| `0x0008` | `id/title` | L1 (`CC0`) | 16,384 (`14`) | 448 B | 0.581 GB, 13.18M keys | `norm_unicode(artist) \|\| 0x1F \|\| norm_unicode(title)` |
| `0x0009` | `redirects` | L1 (`CC0`) | 16,384 (`14`) | 448 B | 0.437 GB, 12.99M keys | `r:<uuid>` / `dr:<u32>` / `dm:<u32>` / `da:<u32>` |
| `0x000A` | `gid_redirects` | L1 (`CC0`) | 4,096 (`12`) | 384 B | 0.022 GB, 522k retired IDs | `a:<old_uuid>` / `r:<old_uuid>` / `g:<old_uuid>` |
| `0x000B..0x000F` | *(reserved L1)* | L1 (`CC0`) | — | — | — | Reserved (e.g. `redirects_rec` if recording MBIDs ship) |
| `0x0010` | `layer2/muziekweb` | L2 (`ODC-By 1.0`) | 512 (`9`) | 288 B | 0.028 GB, 576k records | `m:<rg_uuid>` / `dm:<u32>` / `bc:<digits>` |
| `0x0011` | `layer2/acousticbrainz` | L2 (`CC0`) | 4,096 (`12`) | 384 B | 0.227 GB, 6.90M recordings | `rec:<mb_recording_uuid>` |
| `0x0012..0x001F` | *(reserved L2)* | L2 | — | — | — | Reserved for attribution-only overlays |
| `0x0020` | `layer3/wiki` | L3 (`CC BY-SA 4.0`) | 4,096 (`12`) | 384 B | `0.070 GB` *(estimate; not built)* | `q:<wikidata_qid_u32>` |
| `0x0021..0x002F` | *(reserved L3)* | L3 | — | — | — | Reserved for share-alike overlays |

Layer 1 is **10.40 GB** in 319,488 shards with 54,250,061 records, and layers 1 and 2 together **10.65 GB** in 324,096 shards with 61,726,277.

---

## 4. Layer 1 Record Schemas and Identification Rules

All JSON records use compact, stable field names, canonical lowercase hyphenated UUID strings for MusicBrainz IDs (`"xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx"`), and unsigned JSON integers for Discogs IDs and counts (eliminating `u8` 255-disc and 255-track overflows). All text fields are plain UTF-8 strings rendered as plain text with zero markup interpretation. Outbound URLs in `urls` MUST pass a compile-time and client-side `https://` allowlist per link category (`discogs.com`, `bandcamp.com` / `*.bandcamp.com`, `wikidata.org`, `allmusic.com`, `*.wikipedia.org`, and validated `https://` official homepages with no credentials or non-standard schemes).

### 4.1 `albums` (`0x0001`)

Key format: `m:<rg_uuid>` (MB release group, optionally merged with an explicit or derived Discogs master/release), `dm:<master_id>` (unlinked Discogs master), or `dr:<release_id>` (unlinked filtered Discogs standalone eligible when `tc >= 4` or carrying at least one classed credit — unified identically across `albums`, `derived_links`, `id/title`, and `id/barcode`).

**Concrete `albums` JSON example:**

```json
{
  "k": "mb",
  "t": "Example Studio Album",
  "y": 1997,
  "pt": "Album",
  "st": ["Live"],
  "ac": [{ "id": "a:11111111-2222-3333-4444-555555555555", "n": "Example Band" }],
  "dc_m": 123456,
  "dl": { "tier": "m1_exact_title_tracks", "dc_id": "dm:123456" },
  "mb_r": "66666666-7777-8888-9999-aaaaaaaaaaaa",
  "tr": [
    { "d": 1, "p": 1, "t": "Opening Track", "ds": 2415, "rec": "bbbbbbbb-cccc-dddd-eeee-ffffffffffff" }
  ],
  "mb_p": {
    "R": ["producer", "writer"],
    "a": ["11111111-2222-3333-4444-555555555555"],
    "c": { "p": [[0, [0]]], "w": [[0, [0]]] },
    "cr": { "p": [[0]], "w": [[1]] },
    "format_version": 1,
    "l": [[["openingtrack", 0]]],
    "norm_version": 1,
    "p": [["22222222-3333-4444-5555-666666666666", "Example Producer", []]],
    "r": [],
    "rr": []
  },
  "dc_p": {
    "R": ["Mastered By", "Producer"],
    "a": ["11111111-2222-3333-4444-555555555555"],
    "e": [[0, 0, 3]],
    "format_version": 1,
    "norm_version": 1,
    "p": [["22222222-3333-4444-5555-666666666666", "Example Producer", []], ["98765", "Example Engineer", []]],
    "s": [{ "M": [[1, null]], "p": [[0, null]] }],
    "sr": [{ "M": [[0]], "p": [[1]] }],
    "t": [["openingtrack"]]
  },
  "g": ["Electronic"],
  "s": ["Ambient"],
  "st_co": [
    { "k": "recorded_at", "n": "Example Sound Studio", "dc_id": 44512 }
  ],
  "urls": [
    { "k": "wikidata", "u": "https://www.wikidata.org/wiki/Q12345" }
  ],
  "mb_x": {
    "places": [{ "k": "recorded_at", "n": "Example Studio", "area": "GB" }],
    "series": [{ "id": "s:cccccccc-dddd-eeee-ffff-000000000000", "n": "Example Series" }],
    "iswc": ["T-000.000.001-0"],
    "lineage": [{ "k": "remix_of", "rec": "dddddddd-eeee-ffff-0000-111111111111" }]
  }
}
```

Key compilation and validation rules:
- **Normative credit parts (`mb_p`, `dc_p`):** Compiled strictly per [`HUB-SPEC.md`](HUB-SPEC.md) §13 with the role detail of §15.1/§15.2 (`format_version: 1`, `norm_version: 1` at Unicode `16.0.0`, `R`/`sr`/`cr`/`rr` emitted, `ei`/`en` omitted in v1). When nothing contributes to a part, the field is omitted (`null` / absent), never emitted as an empty versioned part. Discogs releases stream directly from the gzip XML dump (for the `<anv>` credited-as spellings).
- **Archive vs. hub validation profiles:** The compiled archive enforces a strict canonical profile (`deny_unknown_fields`, unique normalized titles within each `dc_p.t[i]`, checked `i64` overflow and global release-ID uniqueness if `ei`/`en` are ever present, rejecting corrupt detail fields in an archive shard). When a hub merges external or future credit parts, it applies `HUB-SPEC.md` §12/§15.4 acceptance rules (ignoring unknown fields after §12 token checks and dropping a malformed optional detail/identity group independently).
- **Doubtful links:** A crosswalk release pair made only by a barcode or catalogue number is in question unless the release titles are the same and the artists are linked. Two things settle it, in this order:
  1. **Verdicts.** `--code-link-verdicts` names a TSV of what readers decided about an album and a Discogs entry: `same` keeps the link, or makes it where nothing else does; `holds` (a set with the album in it), `part` (one disc or volume of it), `related` and `different` refuse it; `edition` is about one release of it (below); `unclear` leaves it to the rule. They apply to links by URL and derived links too. A link by URL is refused only if readers from two vendors agreed, and either the entry they named instead gives the album its credits or opens it, or the entry was read as another album. What only a `same` links ranks after the crosswalk, for an album's one source of credits and for redirects. See [`curation/code-links/README.md`](../curation/code-links/README.md) for what happens when records change.
  2. **The rule** (`code_links.rs`). A pair with different titles is refused unless something else backs it: half of the longer list's distinct track titles are on both; or the lists are equally long and their lengths fit; or a name agrees (one title inside the other, or a shared artist whose titles could agree) and the lists are equally long or run for the same time to within 2%. A shared artist also needs one length in five to be near when the lists are equally long, and a single's length to fit. If either side has no track list, only one title inside the other will do, whoever the artists are. Placeholder titles count for nothing, and either side of a Discogs `A = B` title counts.

  Albums and masters are ranked by the release pairs that are left. Beside the telemetry, `refused_code_links.tsv` lists the refused pairs that only a code links, and `code_links_to_read.tsv` the entries still to be read: those kept on evidence that was often wrong when read, those refused although a name agrees or the album has no other link, and what was read before and has changed. No reader fetches either.
- **Credits from sets and volumes:** An entry read as `holds` or `part` is not linked to the album. It stays an entry of its own, and its redirect does not open the album. But the album takes the credits on the tracks both have, as an ordinary edition of `dc_p` with the album's own track list. A hub needs nothing new for it.
  1. **Finding the tracks** (`set_credits.rs`). Only in the release that was read, and only while it is as it was read: another edition of a set may lack the album, and hold other recordings of its songs. The best run of its lines for the album's tracks, in order, by title or length. Titles do not count if the lengths are more than 10 seconds apart. A length alone counts only beside another track of the run, and only if neither title is found elsewhere on the other side. Where several runs are equally good, only the pairs that all of them have count. At least three in five tracks must be found, of the album for a set and of the volume for a volume.
  2. **The same recordings.** A set often has the album's songs twice, live and not. If at least half of the tracks found have a length on both sides, the lengths settle it: a middle gap of up to 3 seconds shows the same recordings, for the tracks that have a length, and one of more than 6 refuses. Otherwise four in five tracks must be found, every heading over them (or the title of the set) must say live, session, demo, remix and so on just as the album does, and a title that is in the set twice is left out.
  3. **Which credits.** Those whose place names lines for certain: a position that one line has, a range between two of them, or `CD 2`. If any piece of a place is something else, the credit is left out. So are those on the whole set or on a heading. A studio credit on a whole volume is for all of its tracks. All volumes of an album make one edition.
  4. **Beside what the album has.** A hub takes a class from Discogs or from MusicBrainz, so a set's credits on a few tracks would replace those of the whole album. They are kept only in classes that neither the album's own Discogs entry nor `mb_p` has anyone in. A set brings no ID for a name that the album's own editions have, since that could turn someone there into another person. An album that `--link-overrides` links to the entry gets nothing more from it.
- **One edition of an entry:** Discogs files a remix single under the original's master, where MusicBrainz has two albums. The verdict `edition` on `dr:<release>` ties an album to that release alone, whatever master it has, and refuses it the master. The album then has `dc_p`, genres and styles from its editions, before any master or release that the crosswalk links it to, and no `dc_m`. The redirect and the barcodes of such a release open that album first. The master, its page and its other albums have the release as before.
- **M:N crosswalk and lone-release addressing:** When an MB RG links to multiple Discogs masters, the compiler picks one canonical master by `(by_url DESC, remaining release_pairs DESC, master_id ASC)`. When a Discogs master links to multiple MB RGs, `dc_p` embeds inline in each linked RG. MB RGs linked only to lone Discogs releases (`master_id IS NULL`) build `dc_p` via `DiscogsSelector::Releases(linked_rids)`. Such a release serves every album that a `same` verdict ties to it, as a master does. Its redirect opens the album the crosswalk links it to (by URL, then barcode, then the lowest MB release ID), and one tied by verdict only if there is no other.
- **Derived MB ↔ Discogs album links (`dl`):** Unlinked MB RGs and unlinked eligible `dm:`/`dr:` albums join deterministically when they form a **global 1:1** match on `(norm_artist, norm_title)`, match exact `tc > 0`, agree on `>= 80%` ordered normalised track titles, have parity on version words (`live`, `concert`, `session`, `acoustic`, `unplugged`, `demo`, `remix`, `karaoke`, `tribute`, `instrumental`, `commentary`), and have non-contradicting `<= 3 s` track durations (mandatory when `tc == 1`). The tier `m1_exact_title_tracks` stands for this rule. Accepted links attach `dc_p`, emit `dm:`/`dr:` redirects, and record `"dl": { "tier": "m1_exact_title_tracks" | "override_force" | "link_step_a" | …, "dc_id": "dm:..." | "dr:..." }`. Curated `--link-overrides` (`deny` / `force`) validate canonical IDs, endpoint existence, and crosswalk/force conflicts. What is left without a link then gets one in [steps](../curation/missing-links/README.md), if a pair passes their tests.
- **Studio companies (`st_co`), URLs (`urls`) and the rest of MusicBrainz (`mb_x`):** `Recorded At` / `Mixed At` / `Mastered At`; allowlisted `https://` categories; and `places`, `series`, `iswc` and `lineage` of the album. Discogs `notes` are left out.

### 4.2 `people` (`0x0003`)

Every person and group of MusicBrainz, and those that only Discogs credits, keyed by `a:<mb_artist_uuid>` when unambiguously MB-linked and `da:<dc_artist_id>` otherwise. Compiling `people` requires `albums` so inverted credits derive directly from the album builder.

Fields:
- `n` (canonical name), `sn` (optional sort name), `nv` (Discogs `<namevariations>`, bounded by `MAX_CREDITS_PARSE` and tracked in `CorpusCensus`), `ty` (person/group/orchestra/choir/character/other), `ls` (`{b?, e?, ended}`), `ar` (optional name of the area), `dc_ids` (`[u32]`), `qid` (optional numeric Wikidata QID), `isni` (`[str]`), `ipi` (`[str]`), `enwiki` (optional canonical English Wikipedia slug).
- `p18` (optional CC0-safe Wikimedia Commons filename pointer — see Section 6.1; no `CC BY-SA` wikitext `extmetadata` in Layer 1).
- `urls` (allowlisted `https://` MB artist URLs), `rel_mb` (embedded `l_artist_artist` edges), `dc_g` (Discogs artist graph IDs-only `{"m":[u32],"g":[u32],"a":[u32]}`).
- `dg` (discography release-group summaries), `mc` (inverted MB credits derived from `mb_p` classes), `dc` (inverted Discogs credits in seven classes, mastering `M` and artwork `a` included: an album is on a person's page if at least two of its editions credit them in a class, and at least half of those that credit anyone in it. If only one edition of an album credits anyone, in any of the 9 classes, that one is enough where MusicBrainz has the album. A record that only Discogs has always needs two).
- `special_purpose: true` (optional boolean) and `truncated: true` (optional boolean: `dg`, `mc`, `dc`, `nv` or `urls` was cut) per Section 5. The record does not say which. It can only be a list that is as long as its cap.
- **Ambiguity-aware artist identity (`ArtistIdLinks`):** Crosswalk (`crosswalk.artist_mb_discogs`) precedes Wikidata `(P434, P1953)`, validating canonical decimal text before integer conversion and ignoring malformed Wikidata Discogs IDs per `HUB-SPEC.md` §13.1/§13.8. Ambiguity is evaluated within the **first applicable source**: an unambiguous crosswalk MBID wins even if Wikidata names conflicting IDs, whereas a Discogs artist ID linked to `>= 2` distinct MBIDs within the first applicable source remains unlinked uniformly across all surfaces — represented in each surface's native key syntax: bare canonical decimal string (`"98765"`) inside credit parts (`dc_p.p` / `dc_p.a`, per `HUB-SPEC.md` §13.6), `da:<id>` for atlas entity addressing (`people` shard key, album `ac`, and no `da:<id>` redirect emitted), and numeric `u32` inside `dc_g`.
- **Single-album display-only dedup:** On one rendered album page, an unlinked non-UUID Discogs key matching an MB UUID on identical cleaned printed name (case-insensitive UUID check; never double-stripping a Discogs numeric suffix) may be collapsed for display only; two distinct MB UUIDs or within-source keys are never collapsed, and serialized parts stay untouched.

### 4.3 `id/discid` (`0x0004`) and `id/cdstubs` (`0x0005`)

- **Key (20 raw bytes):** Decode MusicBrainz's 28-character modified Base64 DiscID (alphabet `A-Za-z0-9._`, padding `-`) into its exact 20-byte SHA-1 digest. Reject any DiscID whose length is not 28, contains out-of-alphabet characters, or has non-zero unused pad bits.
- **`id/discid` JSON body:**
  ```json
  {"c":[{"rg":"11111111-2222-3333-4444-555555555555","r":"66666666-7777-8888-9999-aaaaaaaaaaaa","mp":1,"tc":12}]}
  ```
  Both `mp` (`medium_pos`) and `tc` (`track_count`) are JSON integers (`u32`), since some are above 255.
- **`medium_pos > 1` bonus-disc guardrail:** Candidate metadata carries `mp`; if every DiscID candidate has `mp > 1`, the matcher MUST NOT auto-attach on DiscID alone without title confirmation so standalone EP rips do not auto-attach to deluxe parent albums.
- **`id/cdstubs` JSON body:** `{"a":"<artist>","t":"<title>","bc":"<barcode>","tc":12}` — low-priority title hint only; never auto-attaches an MBID directly.

### 4.4 `id/barcode` (`0x0006`)

- **Standalone normalization rule:** Strip all non-ASCII-digit characters; strip leading `'0'` characters while length `> 12` (collapsing 13-digit `0`-prefixed UPCs to canonical 12 digits while preserving genuine 13-digit EAN-13); reject strings with length `< 8` or `> 14`; exclude crowd barcodes linked to `> 50` distinct albums. Client lookup also extracts `.cue` `CATALOG` barcodes.
- **JSON body:**
  ```json
  {"c":[{"id":"m:11111111-2222-3333-4444-555555555555","tc":[10,12],"th":"a3f91b02"}]}
  ```
  Track counts `tc` are JSON integers (`u32`). `th` is the 8-character lowercase hex prefix (first 4 bytes) of `blake3(norm_unicode(title))` using the exact Section 4.6 normalization function.

### 4.5 `id/dur_ds` (`0x0007`) — Fixed-Width Binary Exception (`tc >= 3`)

`id/dur_ds` indexes individual complete `>= 3`-track MB media — including individual media of multi-disc releases. The discs of a set are not joined into one list.

**Exact little-endian wire grammar:**
- Uses the same outer `ShardPayload` record loop (Section 2.1), with `key_len == 10` and `record_kind == 0`.
- **10-byte cell key:**
  ```text
  CellKey :=
    u16_le  tc      // track count, 3..=65535
    u16_le  b0      // track 0 bin = d_ds[0] / 300
    u16_le  b1      // track 1 bin = d_ds[1] / 300
    u16_le  b2      // track 2 bin = d_ds[2] / 300
    u16_le  b3      // track 3 bin = d_ds[3] / 300 if tc >= 4, else 0
  ```
- **Cell body (`body_bytes`):**
  ```text
  CellBody :=
    u16_le  entry_count                 // 1..=16_384 parser ceiling (compiler emits <= 8_192)
    u8      cell_flags                  // bit 0 (0x01): truncated; bits 1..7 MUST be 0
    Entry[entry_count]                  // deduplicated and sorted lexicographically by
                                        // (rg_uuid, rel_uuid, medium_pos, durs_ds)

  Entry :=
    [u8; 16]         rg_uuid            // big-endian RFC 4122 bytes
    [u8; 16]         rel_uuid           // big-endian RFC 4122 bytes
    u16_le           medium_pos         // 1-based medium position within the release
    [u16_le; tc]     durs_ds            // deciseconds (0.1s), clamped at 65535
  ```
  Exact byte length check (using checked arithmetic): `entry_len = 34 + 2 * usize::from(tc)`, `body_len == 3 + usize::from(entry_count) * entry_len`. Reject `entry_count == 0`, `entry_count > max_dur_cell_entries_parse` (`16,384`), `(cell_flags & 0xfe) != 0`, or any length mismatch or integer overflow.
- **Deterministic deduplication:** The compiler deduplicates entries by `(rg_uuid, rel_uuid, medium_pos, durs_ds)` and sorts them lexicographically, while preserving distinct multi-disc media that share identical durations.
- **Truncated-cell guardrail:** If a cell exceeds the compiler emission cap (`max_dur_cell_entries_emit = 8,192`), the compiler emits the first `8,192` lexicographically sorted entries and sets `cell_flags |= 0x01`. **If `cell_flags & 0x01 != 0`, the reader marks the duration stage truncated and the matcher MUST NEVER auto-attach any candidate from that cell as a unique duration match:** candidates from a truncated cell may be supplied alongside title evidence only, never treated as complete or unique.

**Quantization, probing, and safety guards:**
1. **Half-up decisecond quantization (in `u64`):** `d_ds = ((duration_ms + 50) / 100).min(65535) as u16`. Cell bin `b_i = d_ds[i] / 300` (30.0 s bins).
2. **Neighboring-bin Cartesian probes (Stage 3a) and `tc == 3` candidate-only guardrail:** Given query deciseconds `q_ds[0..tc]` (`tc >= 3`) and retrieval tolerance `tol_ds`, **retrieval MUST cover the matcher's full tolerance (`tol_ds`, `±2.0 s` by default in `atlas-reader`)**, so that it never drops a rival album that would make a tie. Compute for each `i in 0..min(4, tc)` the inclusive bin range `lo_i = q_ds[i].saturating_sub(tol_ds) / 300` to `hi_i = q_ds[i].saturating_add(tol_ds).min(65535) / 300` (with `b3 = 0` when `tc == 3`). Probe every cell in the Cartesian product (`<= 16` cells for `tc >= 4`, `<= 8` cells for `tc == 3`) and accept candidates where `(d_ds[i] as i32 - q_ds[i] as i32).abs() <= tol_ds as i32` for all `i in 0..tc`. **`tc == 3` duration hits are strictly candidate-only:** they MUST NEVER independently trigger automatic attachment or break Stage 4 title ambiguity; they feed candidates to the matcher, which needs titles and names to agree as well. If any probed cell carrying a match (or covering the query bin) has `cell_flags & 0x01 != 0`, mark the duration stage truncated and prohibit automatic unique duration attachment.
3. **Saturated `65535` guard:** Lengths clip at `6553.5 s`. A track with `d_ds == 65535` or `q_ds == 65535` represents `>= 6553.5 s`, never an exact duration, and MUST be flagged so it cannot independently establish an automatic attachment without non-saturated track or title confirmation.
4. **Zero-storage Stage 3b pitch-normalized fallback:** This one is bounded and can miss a candidate: it probes for a shift of up to 2.5%, and accepts what it finds up to 3%. It runs on `>= 3`-track folders to supply drifted-pitch candidates (e.g., vinyl speed drift), keeping the `tc == 3` candidate-only restriction (`tc == 3` never auto-attaches). For each `i in 0..min(4, tc)`, expand the bin probe range to `floor(q_ds[i] * 0.975) / 300 ..= min(65535, ceil(q_ds[i] * 1.025)) / 300` (with `b3 = 0` when `tc == 3`). For each candidate, compute `ratio = sum(d_ds) / sum(q_ds)` in `f64`, require `0.970 <= ratio <= 1.030`, compute `q_norm[i] = ((q_ds[i] as f64) * ratio).round().clamp(0.0, 65535.0) as i32`, and check `|d_ds[i] as i32 - q_norm[i]| <= tol_ds as i32` for all tracks.

### 4.6 `id/title` (`0x0008`)

- **Pinned Unicode version:** Compiler and readers pin **Unicode 16.0** (`"unicode_version": "16.0.0"` in `manifest.json`).
- **Variant stripping order (strictly BEFORE punctuation removal):**
  To produce the title variants, each of which is hashed to a shard by itself, strip delimiters from the raw title **before** punctuation removal so the delimiter tokens are still present:
  - **(a) Verbatim title:** unchanged raw title.
  - **(b) Parenthetical-stripped variant:** strip trailing `(...)` or `[...]` parenthetical segments.
  - **(c) Subtitle-stripped variant:** strip trailing non-parenthetical subtitle on `: `, ` - `, or ` / `.
- **Frozen Unicode normalization (`norm_unicode`):** Applied to the artist and to each title variant produced above:
  1. Apply Unicode 16.0 NFKC, then full Unicode 16.0 case folding.
  2. Replace every contiguous run of code points NOT in Unicode General Category `L` (Letter) or `N` (Number) with a single ASCII space (`0x20`), then trim leading and trailing ASCII spaces.
  3. **Overlong component truncation:** Clamp `norm_unicode(artist)` to `<= 512` UTF-8 bytes and `norm_unicode(title)` to `<= 511` UTF-8 bytes at the highest valid UTF-8 char boundary, re-trimming any trailing ASCII space before joining or applying suffix fallback. This guarantees every emitted `id/title` key is `<= 1,024` bytes (`512 + 1 + 511`) without splitting multi-byte characters.
  4. Omit any record whose normalized artist or normalized title is empty.
- **Canonical key:** `norm_unicode(artist) || 0x1F || norm_unicode(title)` (UTF-8 bytes, guaranteed `<= 1,024` bytes).
- **Client-side fallback query:** If the verbatim lookup misses, the client retries after stripping a trailing ` ep`, ` lp`, or ` single` token from the normalized title (after `norm_unicode` and component clamping).
- **Candidate body & exhaustive candidate retrieval (`retrieve_candidates`):**
  ```json
  {"c":[{"id":"m:11111111-2222-3333-4444-555555555555","y":1997,"tc":[10,12]}],"truncated":false}
  ```
  A reader returns **all competing per-stage candidates** (`retrieve_candidates` across DiscID, barcode, durations using the matcher's full tolerance, and title, and what the pitch fallback finds) together with what it knows about each list (`truncated`, `saturated_65535`, `mp`, `tc == 3`). The matcher decides whether one of them is the album, and whether two are too close to choose between, which is narrower than there being more than one. A title match alone is never enough to attach anything: the number of tracks has to agree, too. Crowd keys exceeding `max_title_candidates_emit` (`8,192`) keep the top entries sorted deterministically by `(source_priority [m < dm < dr], edition_or_release_count desc, canonical_id asc)` and set `"truncated": true`.

### 4.7 `redirects` (`0x0009`) and `gid_redirects` (`0x000A`)

- **`redirects` (`0x0009`):** Maps release UUIDs to release groups (`r:<rel_uuid>` -> `{"rg":"<rg_uuid>","dc_m?":<u32>,"dc_r?":<u32>}`) and Discogs IDs to linked MB canonical IDs (`dr:<u32>`, `dm:<u32>`, `da:<u32>` -> `{"to":"m:<uuid>|a:<uuid>"}`).
- **`gid_redirects` (`0x000A`):** Maps retired MusicBrainz GIDs for artists, releases, and release groups (`a:<old_uuid>`, `r:<old_uuid>`, `g:<old_uuid>` -> `{"to":"<canonical_uuid>"}`). Retired recording IDs are left out: only `layer2/acousticbrainz` is looked up by recording, and it has current IDs alone.

---

## 5. Special-Purpose Artists, Parser Ceilings, Emission Caps, and Census Gate

V1 separates hard reader safety ceilings from compiler logical emission caps so the `>= 2×` headroom gate protects untrusted parsing without rejecting intentional crowd-key truncation:

1. **Special-purpose / sentinel artists:** Placeholder entities carry hundreds of thousands of unrelated credits and would blow past any reasonable inverted-card overflow budget. MusicBrainz's official 12 special-purpose MBIDs are the normative target (`HUB-SPEC.md` §8: `Various Artists` `89ad4ac3-39f7-470e-963a-56509c546377`, `[unknown]` `125ec42a-7229-4250-afc5-e057484327fe`, `[no artist]` `eec63d3c-3b81-4ad4-b1e4-7c147d4d2b61`, `[dialogue]` `314e1c25-dde7-4e4d-b2f4-0a7b9f7c56dc`, `[anonymous]` `f731ccc4-e22a-43af-a747-64213329e088`, `[traditional]` `9be7f096-97ec-4615-8957-8d40b5dcbc41`, `[data]` `33cf029c-63b0-41a0-9855-be2a3665fb3b`, `MusicBrainz Test Artist` `7e84f845-ac16-41fe-9ff8-df12eb32af55`, `[Disney]` `66ea0139-149f-4a0c-8fbf-5ea9ec4a6e49`, `[theatre]` `a0ef7e1d-44ff-4039-9435-7d5fefdeecc9`, `[church chimes]` `90068d37-bae7-4292-be4a-704c145bd616`, `[language instruction]` `80a8851f-444c-4539-892b-ad2a49292aa9`). The compiler leaves out the lists of the first seven so far, and the other five still have theirs. Separately, raw Discogs placeholder IDs (`Various` `194`, `Unknown Artist` `355`, `No Artist` `118760`) are excluded from inverted `people` cards when unlinked:
   - Inside `albums` credit parts (`mb_p`, `dc_p`), special-purpose artists are carried as ordinary people so the hub applies `HUB-SPEC.md` §8's MBID-based `special` marking during merge (Discogs placeholders linked via crosswalk to those MBIDs receive the same MBID key per §13.6).
   - Inside `people` (`0x0003`), the compiler emits core header fields with `"special_purpose": true` and omits `dg`, `mc`, and `dc` for those MBIDs and the raw Discogs placeholder IDs.

2. **Hard parser safety ceilings (enforced by every reader on untrusted input).** The highest value of the December 2026 build is before anything was cut:

| Parser ceiling | Highest value | Limit |
|---|---:|---:|
| `disc` / `medium_pos` / `track_count` | — | JSON `u32` |
| `max_key_bytes_parse` | `881 B` | `2,048 B` |
| `max_title_candidates_parse` | `5,405` | `16,384` |
| `max_credits_parse` (`mb_p`/`dc_p`, `mc`, `dc`, `nv`) | `16,090` | `32,768` |
| `max_role_strings` (`mb_p.R`, `dc_p.R`) | `289` | `32,768` |
| `max_tracks_parse` (`tr`, `mb_p.l`, `dc_p.t`) | `6,666` | `16,384` |
| `max_dur_cell_entries_parse` | `3,444` | `16,384` |
| `max_urls_parse` | `55` | `128` |
| `max_string_bytes_parse` | `17,691 B` | `65,536 B` |
| `max_url_bytes_parse` | `802 B` | `2,048 B` |

3. **Compiler logical emission caps (intentional truncation boundaries):**

| Compiler Cap | Emission Limit | Exceeded-Cap Policy |
|---|---:|---|
| `max_key_bytes_emit` | `1,024 B` | Normalized `id/title` components clamped to `<= 512 B` / `<= 511 B` on UTF-8 char boundaries (Section 4.6); any irreducible key `> 1,024 B` is dropped and logged in the build summary |
| `max_title_candidates_emit` | `8,192` | Deterministic MB-first popularity sort + `"truncated": true` |
| `max_credits_emit` | `16,384` | Newest year first, then album and class + `"truncated": true` |
| `max_tracks_emit` | `8,192` | Deterministic track-order prefix + `"truncated": true` |
| `max_dur_cell_entries_emit` | `8,192` | Deterministic `(rg_uuid, rel_uuid, medium_pos, durs_ds)` prefix + `cell_flags \|= 0x01` (blocks Stage 3 unique auto-attach) |
| `max_urls_emit` | `64` | Priority-ordered allowlisted categories + `"truncated": true` |

4. **No silent truncation:** Every capped JSON array MUST emit `"truncated": true` on its enclosing object when any entry is omitted, and every capped `id/dur_ds` cell MUST set `cell_flags & 0x01`.
5. **Mandatory publish-time `>= 2×` headroom census gate:** Every monthly build computes exact maxima across 100% of emitted records (including nested `mb_p.l` / `dc_p.t` track lists, `person.nv`, array lengths, key byte lengths, compressed/uncompressed shard sizes, overflow sizes, and truncated entity counts). Publication is **blocked** if any **untruncated structural maximum exceeds 50% of its hard parser safety ceiling** (`>= 2×` headroom) or if any normal shard exceeds 80% of the `1 MiB` decompressed / `256 KiB` compressed ceiling. Intentionally capped crowd keys emit `"truncated": true` (or `cell_flags & 0x01`) and log their exact count in the human-reviewed build summary rather than falsely failing the headroom gate.

---

## 6. License Boundaries, Layer 2, and Layer 3 Overlays

### 6.1 Layer 1 (`CC0 1.0`) and portraits

Layer 1 has nothing but `CC0 1.0` / public-domain facts. MusicBrainz's part of it comes from the core dump, `mbdump.tar.bz2`, and from the CD stubs. The derived dump, `mbdump-derived.tar.bz2`, is under [CC BY-NC-SA 3.0](https://creativecommons.org/licenses/by-nc-sa/3.0/), and the compiler reads none of its tables. A test holds it to that. In two fields of `albums` it shows:

- `g` has the genres of Discogs, from the album's master or from the one edition that the album is, and `s` the styles. Albums tied only to releases without a master have neither, although Discogs has genres for all of those releases and styles for most. MusicBrainz's genres are tags of its users, which are in the derived dump, so an album without a Discogs entry has none.
- `y`, the year an album of MusicBrainz first came out, is the earliest year among the dates of its releases, cancelled ones aside. `people` repeats it. A candidate in `id/title` has the earliest year that MusicBrainz or Discogs gives for the album.

For artist portraits:
- **No `CC BY-SA` wikitext in Layer 1:** `imageinfo` `extmetadata` fields (`Artist`, `Credit`, `UsageTerms`) derive from Wikimedia Commons wikitext (`CC BY-SA`), whereas Structured Data on Commons (`SDC`) statements and Wikidata `P18` filenames are `CC0`. Layer 1 `people` records store only the CC0 `P18` canonical filename / Commons file key. Human-readable `CC BY-SA` credit strings are never baked into Layer 1 bytes; clients fetch portrait attribution metadata on demand when fetching a portrait. Layer 3 Wikipedia article `tasl` attribution (Section 6.3) covers article prose only and **does not substitute for Wikimedia Commons portrait attribution**, which remains separately tracked per Commons file.
- **Wikimedia thumbnails:** Clients construct thumbnail requests strictly against compiled-in Wikimedia hosts (`thumb.wikimedia.org` or exact percent-encoded `upload.wikimedia.org` path from validated filename components), request **only standard MediaWiki widths (`250`, `330`, `500`, `960`, `1280` px)** — arbitrary widths like `317 px` return HTTP `400` (`"Use thumbnail sizes listed on https://w.wiki/GHai"`).

### 6.2 Layer 2 Overlays (`0x0010` Muziekweb, `0x0011` AcousticBrainz)

- **`layer2/muziekweb` (`0x0010`, `ODC-By 1.0`, `512` shards):** An overlay of its own, carrying curated SKOS genre IDs referencing content-addressed blob `vocab_mw_genres` (`632` active hierarchical `HFD`/`CAT`/`T00` nodes with 100% 4-language `nl`/`en`/`fr`/`de` labels, `15.3 KB`), linked performer IDs (`134,521` performers), and `mw_id` for `ODC-By 1.0` attribution links. Explicitly contains **0 moods, 0 album keywords, and 0 tracks**.
  - **Concrete JSON record shape (`m:<rg_uuid>` / `dm:<u32>` / `bc:<digits>`):**
    ```json
    {
      "mw_id": "JK123456",
      "mw_url": "https://www.muziekweb.nl/Link/JK123456/",
      "genres": ["HFD0012", "CAT0145"],
      "performers": [{ "mw_id": "M00000123456", "n": "Example Performer" }]
    }
    ```
  - **`ODC-By 1.0` attribution display obligation:** Whenever Muziekweb genre labels, hierarchy tags, or performer links are displayed in a client UI or included in an export, the surface MUST display clear attribution to Muziekweb (`"Data: Muziekweb"`, a link to `mw_url` or `https://www.muziekweb.nl/`, and an `"ODC-By 1.0"` licence notice that links to `https://opendatacommons.org/licenses/by/1-0/`) and keep the `mw_id` it came from.
  - **Passing on the overlay itself** needs the licence or its address with it, and the notices kept.
- **`layer2/acousticbrainz` (`0x0011`, `CC0`, `4,096` shards):** Frozen `2022-06-23` CC0 dump storing 6 core scalars `(bpm, key_scale, loudness [2-decimal], dynamic_complexity, danceability, onset_rate)` with one submission of each recording. Rows that turn out to be one recording once retired IDs are resolved are put together, by the median of each number and the most frequent key and scale. It ends in June 2022, so hardly any album since then is covered.
  - **Concrete JSON record shape (`rec:<mb_recording_uuid>`):**
    ```json
    {
      "bpm": 122.4,
      "key": "A",
      "scale": "minor",
      "loudness": -8.6,
      "dyn_cplx": 3.41,
      "danceability": 1.18,
      "onset_rate": 4.25,
      "n_sub": 5
    }
    ```

### 6.3 Layer 3 (`0x0020` `layer3/wiki`, `CC BY-SA 4.0`)

**Not built.** The registry, the record and its checks exist, and the compiler does not write it. It is an opt-in pack of its own, meant to be made from Wikimedia Enterprise's monthly Structured Contents of the English Wikipedia: one record for each music artist and album that Wikidata links to an article.

- **Schema (`q:<wikidata_qid>`):** Optional plain-text `abstract` within the 65,536-byte limit on strings, short `desc`, normalized music `infobox` fields, optional cited influence graph (`inf_in`, `inf_out`), and **mandatory inline `tasl` attribution**:
  ```json
  {
    "tasl": {
      "title": "Example Band",
      "url": "https://en.wikipedia.org/wiki/Example_Band",
      "rev_id": 1234567890,
      "date_modified": "2026-12-01T01:35:17Z",
      "license_id": "CC-BY-SA-4.0"
    },
    "abstract": "Plain-text lead summary with zero wikitext or HTML...",
    "infobox": { "origin": "London, England", "years_active": "1994–present" },
    "inf_in": [12345, 67890],
    "inf_out": [54321]
  }
  ```
- **Attribution overhead and portrait separation:** Inline `tasl` keeps `CC BY-SA 4.0` attribution inseparable from every displayed Wikipedia extract. Layer 3 bytes never mix into Layer 1 shards, and Wikipedia article `tasl` attribution **does not substitute for Wikimedia Commons portrait attribution**, which remains separately tracked per Commons file (Section 6.1).

---

## 7. Determinism and change

### 7.1 The same inputs give the same atlas

`census.json` has the SHA-256 of every local file that went in, and four marks of the state of the database: two dates and two counts, which tell most changes of it but do not pin it. Within each shard, records sort strictly ascending by `key_bytes`, every nested array has a total deterministic sort key, and credit parts reproduce the bytes of `HUB-SPEC.md` independently of source row order.

A build is a pure function of `(pinned upstream snapshots, verdicts, link overrides, created_at_unix)`. Nothing is carried over from the generation before.

### 7.2 What changes in a month

`bench-churn` on the Discogs dumps of November and December 2026, with everything else unchanged, gives a model of it: 1.5% of the albums with Discogs credits are new, gone or different, which touches 53% of the shards of `albums`. 2.4% of the people whom Discogs credits have a different list of albums, which touches 49% of the shards of `people`.

A client may therefore refresh different kinds of records at different times.

### 7.3 What is reserved

- `manifest.changed_in_gen`, for a filter that says which records changed. It is `null`.
- `ei` and `en` in `dc_p`, for the identity of editions (`HUB-SPEC.md` §15.3). They are left out.
- The free namespace IDs of each layer (section 3).
