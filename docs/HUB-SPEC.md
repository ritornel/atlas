# Credits from per-edition documents: what a catalogue builds and a hub does

This specifies, completely, how a catalogue builds an album's two credit parts from its source data (section 13), and how a hub turns those parts and its own track titles into credits (sections 1 to 12), so that two builders give the same bytes and two hubs the same result. In the atlas the parts are `mb_p` and `dc_p` of a record in [`albums`](schema.md#41-albums-0x0001). `crates/atlas-credits` is the builder, and it checks a part as section 12 asks. The hub's side is not in this repository. Conformance fixtures for both are in [`conformance/`](../conformance/README.md).

Everything here is exact. Where a choice could be read two ways, the one written is the one meant. "Must" is not used: every step is required.

## 1. Inputs

- **The Discogs part** of the album (section 2), or none.
- **The MusicBrainz part** of the album (section 3), or none.
- **The hub's titles:** the album's tracks as the hub holds them, in order, each a string or null.

The output (section 9) is, for each of nine classes, a set of people, each with a scope: the whole album, or a set of the hub's normalised titles, and the marks a display needs.

**Classes and their codes:** producer `p`, writer `w`, player `l`, recording `r`, mixing `m`, mastering `M`, artwork `a`, a pressing's own `x`, business `b`. The first five are the **studio classes**.

**People** are identified by **keys**, opaque strings compared for equality only, with no Unicode transformation. A key may be a MusicBrainz artist ID, a Discogs artist ID, or a printed name; the hub never interprets one. The same key in both parts is the same person.

**Numbers and indexes.** Every index (into `p`, `t`, `s`, a track list, or `l`) starts at zero. Track places and recording units are signed 64-bit integers; a unit is an opaque name for a recording, not an index. Edition counts are positive, and their sum over a document fits in an unsigned 64-bit integer. All count arithmetic in section 8 (sums, doubling, comparisons) is exact integer arithmetic; only `ratio` (section 5) uses floating point.

**Strings** are sequences of Unicode scalar values (no lone surrogates). Every Unicode property and operation here (categories, numeric types, NFKD, case mappings, combining classes) is that of Unicode 16.0.0.

**Versions.** Each part carries `format_version` and `norm_version`, both integers. This document defines `format_version` 1 (sections 2, 3 and 13) and `norm_version` 1 (section 4 exactly as written here, at Unicode 16.0.0). The normalisation has a version of its own because it can change without Unicode changing.

## 2. The Discogs part

A JSON object:

- `format_version` and `norm_version`: both 1 (section 1).
- `p`: the people, an array of `[key, printed name, [other spellings]]`, with `[]` for no other spellings. Keys are unique within one `p`. Entries elsewhere refer to a person by place in this array.
- `t`: track lists, an array of arrays of normalised titles (section 4), each list already free of repeats.
- `s`: credit sheets, an array of objects mapping a class code to an array of entries. An entry is `[person, null]` (album-wide) or `[person, [places]]` (on tracks): places index the track list the sheet is paired with in `e`. A code that is not one of the nine has entries of the same shape and is ignored.
- `e`: editions, an array of `[track list, sheet, count]`: `count` identical editions with that track list and that sheet.
- `a`: the album's acts, an array of keys.

Every field listed is required, even when empty.

**Decoding a sheet against its track list** gives, per class, per person, a scope:

1. An entry `[person, null]` is album-wide.
2. An entry `[person, [places]]` is the set of titles at those places. A place that is negative or not less than the list's length is ignored. The set may come out empty.
3. Several entries for one person in one class combine: album-wide if any is album-wide, else the union of their title sets.

Editions with no credits at all are not in the document and take no part in anything below.

## 3. The MusicBrainz part

A JSON object:

- `format_version` and `norm_version`: both 1 (section 1).
- `p`: the people, as in the Discogs part.
- `l`: track lists, in the order the catalogue stored them (section 10). Each is an array of `[normalised title, unit]` in track order. A title may appear twice in one list, with different units. **The order of the lists, and of the tracks within each, is significant** (sections 5 and 7).
- `c`: credits on recordings, an object mapping a class code to an array of `[person, [units]]`.
- `r`: credits on releases, an array of `[list, {class code: [[person], ...]}]`: the credits on the releases with that track list.
- `a`: the album's acts, an array of keys.

Every field listed is required, even when empty. In both `c` and `r`, only the studio classes are used; the catalogue stores no others, and any other code is ignored.

## 4. Normalising a title

`N(title)` gives the normalised form. A null title is the empty string. The steps run in order, each on what the one before leaves. Throughout:

- **Ignoring case** applies only to the ASCII words of rules 4.1 and 4.3. A character of the title matches a letter of such a word if it is that letter in either case, or, for `i`, `İ` (U+0130) or `ı` (U+0131); for `k`, the Kelvin sign (U+212A); for `s`, `ſ` (U+017F). Nothing else matches; a character of such a word that isn't a letter (the hyphen in `re-mix`, the space in an exception) matches only itself. (This is Python's `re.IGNORECASE` for these words.)
- **Lower case** means the full default Unicode lowercase mapping (Python's `str.lower()`), which can lengthen a string: `İ` becomes `i` and a combining dot above.
- **Whitespace** means one of these 29 characters: U+0009 to U+000D, U+001C to U+001F, U+0020, U+0085, U+00A0, U+1680, U+2000 to U+200A, U+2028, U+2029, U+202F, U+205F, U+3000. That is the White_Space property plus U+001C to U+001F (Python's `str.isspace()`).
- **Ends with** means at the very end of the text, with nothing after.
- **A word boundary** lies between a word character (rule 4.4) and a character that isn't one, or between a word character and either end of the text.

1. **Featured artists.** Find the first place where one or more whitespace characters are followed by `feat`, `ft` or `featuring`, ignoring case, ending at a word boundary. Delete from there to the end.
2. **Trailing brackets.** Repeat while the title ends with a bracketed group whose start (with any whitespace immediately before it) is not the first character:
   - A bracketed group is `(` or `[`, then content containing none of `(`, `)`, `[`, `]`, then `)` or `]`, then optional whitespace, then the end. The opening and closing brackets need not be the same kind.
   - If the content contains a **version word** and no **exception**, set the version label from it (below), replacing any label set by an earlier pass. A group with an exception, or with no version word, leaves the label as it was.
   - Delete the group, with all whitespace immediately before it.
   
   Because each pass looks at the group now at the end, the label that survives is the one from the leftmost trailing group that has a version word. A group preceded by nothing but whitespace starts at the first character and stays: `" (Live)"` normalises to `live`.
3. **Version words**, ignoring case, each with a word boundary before and after it (the hyphen inside `re-mix` is part of the word): `remix`, `re-mix`, `mix`, `live`, `demo`, `acoustic`, `instrumental`, `session`, `outtake`, `rough`, `dub`, `alternate`, `edit`, `commentary`, `version`, `reprise`. The first version word in the content, reading left to right, is the one that counts; where two start at the same place, the longer counts (`remix` before `mix`). **Exceptions**, ignoring case, anywhere in the content, as plain substrings (not whole words): one of `album`, `lp`, `original`, `explicit`, `clean`, then one space, then `version` or `mix`; or `remaster`. So "(Album Version)" and "(2009 Remaster)" are deleted with no label.
   - **The label.** If the version word found is `mix`, `remix` or `re-mix` (matched ignoring case, as above), the label is `P(content)` (rule 4.4): the whole bracket content. Otherwise the label is the version word as it appears in the title, lower-cased, as it stands (it is not put through `P`). So `(Club Mix)`, `(Club MIX)` and `(Club MİX)` all give `clubmix`, `(Radio MİX)` gives `radiomix`, and `(LİVE)` gives `li̇ve` (with a combining dot). `P` keeps dotless `ı` apart from `i`, so `(Club MıX)` gives `clubmıx`, which does not match `clubmix`.
4. **`P(text)`, the plain form:**
   1. If the text ends with one space (U+0020), `(`, one or more decimal digits (General_Category `Nd`), `)`, delete that ending (Discogs's "(2)").
   2. Replace every `&` with `and`.
   3. Apply Unicode normalisation form NFKD, then full default (non-Turkic) Unicode case folding (Python's `str.casefold()`: `ß` becomes `ss`). The order matters: U+0345 folds to `ι`, a letter, only after NFKD.
   4. Delete every character whose canonical combining class is not 0.
   5. Split into **words**: maximal runs of word characters. A word character is `_`, or a character whose General_Category is `Lu`, `Ll`, `Lt`, `Lm` or `Lo`, or whose Numeric_Type is Decimal, Digit or Numeric. This is Python's `str.isalnum()`, on Unicode 16.0.0 as Python 3.14 has it. Everything else separates words.
   6. If there are two or more words and the first is `the`, drop it.
   7. Join the words with nothing between them.
5. **The result** is `P(what remains)`, followed by `|` and the label if a label was set.

**The version** of a normalised title is the part after `|`, or the empty string. Titles with different versions never match each other.

**Known limit:** a version written after a dash is not recognised: `Song - Live` becomes `songlive`, with no version label, so it is a different title from `song` and may still match it as a near spelling or by place.

**The hub's list `H`** is `N` of each of its titles in order, with later repeats dropped. Titles that normalise to the empty string (null or untitled files) leave one empty title in `H`.

## 5. Matching a stored list to the hub's

`match(H, L)` maps titles of a stored list `L` (normalised, no repeats) to titles of `H`, each title of `H` used at most once:

1. **Same title:** every title of `L` that is also in `H` maps to itself.
2. **Near spellings:** for each title `x` of `L` not yet mapped, in `L`'s order:
   - The candidates are the titles of `H` not yet used, with the same version as `x`.
   - Of those with `ratio(candidate, x) ≥ 0.8`, take the one with the highest ratio, and on a tie the greatest by code-point order.
   - Map `x` to it.
3. **Places:** if `H` and `L` have the same length, then for each place `i` in order, map `L[i]` to `H[i]` if `L[i]` is not yet mapped, `H[i]` is not yet used, and they have the same version.

**`ratio(a, b)`** is `2M / (len(a) + len(b))`, computed as an IEEE double (`2.0 * M / (len(a) + len(b))`), or 1 if both are empty. The comparison with 0.8 and the tie are on that double. Lengths count characters (code points). `M` is the number of characters in matching blocks, found as follows:

1. In the ranges of `a` and `b` being compared (at first, the whole of both), find the longest block of consecutive characters equal in both. On a tie, take the block starting earliest in `a`, and of those, earliest in `b`.
2. **Long titles.** If `b` has 200 or more characters, a character occurring in `b` more than `⌊len(b) / 100⌋ + 1` times is *popular*. Popularity is decided once, on the whole of `b` (separator and version included), before any division into ranges. Then step 1 looks only at blocks with no popular character; if there is none, it takes the empty block at the start of both ranges. The block found is then extended backwards one character at a time while the characters just before it in `a` and in `b` (within the ranges) are equal, and then forwards in the same way. Popular characters can join a block only this way. If `b` is shorter, no character is popular and the extension never adds anything.
3. If the block is empty, stop. Otherwise count its length, and repeat from step 1 on the part of `a` before it with the part of `b` before it, and on the part after it with the part after it.

This is the Ratcliff/Obershelp measure as Python's `difflib.SequenceMatcher(None, a, b).ratio()` computes it, with `a` the candidate from `H` and `b` the title from `L`. It is not symmetric: `ratio("tide", "diet")` is 0.25 and `ratio("diet", "tide")` 0.5.

**`L` is compatible with `H`** if, under `match(H, L)`, every title of `H` is mapped to and every title of `L` is mapped. Order does not matter.

## 6. Placing a decoded sheet on the hub's titles

For a sheet decoded against list `L`:

- With `m = match(H, L)`, an album-wide person stays album-wide.
- A person on tracks gets the set of `m(t)` for each of their titles `t` that `m` maps.
- If that set is empty, the person is not in this sheet for this class.
- A class is **filled** by a placed sheet if at least one person remains in it.

## 7. MusicBrainz credits

1. If there is no MusicBrainz part, or it has no lists, there are no MusicBrainz credits.
2. For each list, in order, let its titles be its titles with later repeats dropped, in order, and its score the number of titles `match(H, titles)` maps. If no list scores above 0, there are no MusicBrainz credits.
3. Otherwise take the first list with the highest score (a later list must score strictly higher to be taken), and build a sheet from it:
   - For each entry `[person, [units]]` of `c`, the person's titles are those that any track of the chosen list with one of those units has. Units are looked up in the complete list, repeated titles included, so two recordings of one title both count.
   - For each `[list, credits]` of `r` naming the chosen list, every person in it is album-wide in that class.
   - A person's evidence in one class combines as in rule 2.3: album-wide wins.
4. Place that sheet on `H` against the chosen list's titles without repeats (section 6).

These are the MusicBrainz credits. Only their studio classes are used.

## 8. The rule

**Editions.** Each `[t, s, n]` of `e` stands for `n` editions. Each has sheet `s` decoded against list `t` and placed on `H` against list `t`, and is **compatible** if list `t` is compatible with `H`.

**`vote(editions, least)`**, for one class:

1. Let `B` be the editions that fill the class.
2. A person passes if they are in at least `least` editions of `B`, and in at least half of `B` (`2 × count ≥ |B|`).
3. Their scope comes from the editions of `B` that have them on tracks; editions that have them album-wide abstain. Let `T` be those editions.
   - If `T` is empty, the scope is album-wide.
   - Otherwise it is the titles in at least half of `T` (`2 × count ≥ |T|`). That set may be empty: the person is kept, with no titles.

**Special-purpose artists** are MusicBrainz's placeholder artists, identified by their artist MBIDs, never by name or by brackets (MusicBrainz often prints them without brackets, as "Traditional"). They are the official list in MusicBrainz's style guide:

| MBID | Name |
|---|---|
| `f731ccc4-e22a-43af-a747-64213329e088` | [anonymous] |
| `33cf029c-63b0-41a0-9855-be2a3665fb3b` | [data] |
| `314e1c25-dde7-4e4d-b2f4-0a7b9f7c56dc` | [dialogue] |
| `eec63d3c-3b81-4ad4-b1e4-7c147d4d2b61` | [no artist] |
| `9be7f096-97ec-4615-8957-8d40b5dcbc41` | [traditional] |
| `125ec42a-7229-4250-afc5-e057484327fe` | [unknown] |
| `89ad4ac3-39f7-470e-963a-56509c546377` | Various Artists |
| `7e84f845-ac16-41fe-9ff8-df12eb32af55` | MusicBrainz Test Artist |
| `66ea0139-149f-4a0c-8fbf-5ea9ec4a6e49` | [Disney] |
| `a0ef7e1d-44ff-4039-9435-7d5fefdeecc9` | [theatre] |
| `90068d37-bae7-4292-be4a-704c145bd616` | [church chimes] |
| `80a8851f-444c-4539-892b-ad2a49292aa9` | [language instruction] |

A key is a special-purpose artist if it is one of these strings, in either part; a Discogs artist ID-linked to one (Discogs's "Traditional" and "Unknown Artist" are) has become it (section 13.6). The parts carry them as they are. A class's evidence **names someone** if it holds a person who is not a special-purpose artist.

Special-purpose artists are left out in exactly two places: the test whether evidence names someone (steps 3 to 5), and the titles MusicBrainz's writers cover (step 3). Everywhere else they are people like any other. In both votes they are counted, and an edition whose class holds only special-purpose artists fills that class and counts in `|B|`.

**For each class `C`,** let `MB` be the MusicBrainz credits in `C` if `C` is a studio class, else nothing, `A` the union of both parts' `a`, and `X` laid over `Y` the people of both, a person in both keeping `X`'s scope (scopes are never united here):

1. If there are no editions at all (no Discogs part, or an empty `e`), the result is `MB`.
2. Otherwise let `own = vote(compatible editions, 1)`.
3. If `C` is writer and `MB` is not empty:
   - If `MB` names someone, each **act** gives up the titles `MB`'s named people cover:
     - An act is a person in `own` who is in `A` and whose key is not in `MB`. Any key in `MB`, a special-purpose artist's included, exempts it. Being in a part's `p`, or having a MusicBrainz credit that section 6's placement dropped, does not.
     - **Covered** titles come from `MB` as section 7 placed it, before any laying over. They are all of `H` if a named person in `MB` is album-wide (a release credit makes them album-wide), and otherwise the union of the named people's placed titles. A recording credit, direct or through a work, covers the hub's titles that its units' titles map to.
     - An act album-wide in `own` keeps the titles of `H` not covered, and is on titles from then on, not album-wide. An act on titles keeps those not covered. An act left with no title is removed from `own`, including one the vote kept with no titles.
   - Then `own` becomes `own` laid over `MB`.
4. If `own` names no one and `C` is a studio class, `own` becomes `vote(all editions, 2)` laid over `own`.
5. If `own` still names no one and `C` is a studio class other than writer, `own` becomes `own` laid over `MB`.
6. The result is `own`.

So for a key in both evidences, step 3 keeps the compatible vote's scope over MusicBrainz's, step 4 keeps the all-edition vote's over the step before, and step 5 keeps the step before over MusicBrainz's.

Consequences worth stating:

- **Acts:** an act is narrowed only when MusicBrainz names writers, and only on the titles they cover. A band credited as writer is replaced by the members MusicBrainz names on those titles, and keeps the titles MusicBrainz says nothing about. With no MusicBrainz writers it stays.
- **Special-purpose artists** are voted on and kept like anyone else. But they never make evidence name someone, so they never trigger the act step. They never cover titles, so they never narrow an act. And evidence holding only them counts as empty in steps 4 and 5, so they never keep the fill or MusicBrainz from supplying named people.
- **Writer fallback:** a named writer from step 3 means step 4 is never reached.
- **Classes outside the studio:** mastering, artwork, a pressing's own and business come only from compatible editions.
- **Counting:** every count is of editions, so `n` identical editions count `n` times: in `least`, in `|B|`, in a person's count, in `|T|` and in a title's count.

## 9. Output

For each class, each person in the result, with their scope: album-wide, or the set of the hub's normalised titles (possibly empty). A display shows an album-wide person on the album and a person on tracks against those tracks. How it shows a person kept with no titles is a display choice; the result includes them.

The printed name of a person is the MusicBrainz part's `p` name if they are in it (whether or not MusicBrainz credits them), else the Discogs part's. Every key in a result is in the `p` of at least one accepted part, since entries refer to people by index and a rejected part (section 12) contributes nothing, so a printed name always exists. Other spellings, where carried, are for matching names elsewhere, never for display.

**Marks.** A person in the result can carry two marks, for display:

- **`special`:** the key is a special-purpose artist (section 8). A display can print it as what it stands for ("Traditional", "Anonymous", "Unknown") or leave it out.
- **`same name`:** another key in the result, in any class, has the same printed name. These are the final printed names of this section, compared exactly as strings, before any display substitution, with no normalisation or alias matching. Every key in the result takes part: special-purpose artists, empty names and people kept with no titles included. Two people Discogs tells apart only by its numbering suffix, which printed names leave out (section 13.7), are marked this way, and so are two MusicBrainz artists of one name. The keys always differ; how a display tells the two apart is its choice.

The marks are on the result, not the parts, because whether two people collide is a fact about a result: two Discogs artists of one name may be in different editions and never meet, or a Discogs name may meet a MusicBrainz one. A builder that kept the suffix for colliding keys would see only one part, and would make a person's printed name depend on who else is in it.

## 10. Order: what matters, and the catalogue's

**Order that changes the result,** which every producer and every copy must preserve:

- **The order of the MusicBrainz lists in `l`.** Section 7 takes the first list with the highest score, so two lists that tie can give different credits in the other order.
- **The order of titles within every stored list** (each list of `t`, and the tracks of each list of `l`). Section 5's near-spelling step goes through `L` in order and uses up titles of `H`, and its place step pairs by position.

**Order that doesn't:** the order of `p`, of the lists in `t`, of `s`, of `e`, of the entries within a sheet, of `c` and `r`, and of `a`. Any reordering of these, with every index remapped, gives the same result.

**The catalogue's order** is part of building a part, in section 13. A hub relies on none of it but the two orders above.

## 11. Result format for conformance

As [`conformance/README.md`](../conformance/README.md) gives it:

- **The result:** an object mapping each class code with anyone in it to `[[key, null or titles], ...]`. Entries are sorted by key and the titles of each by Unicode scalar value, with no locale, folding or normalisation. A class with nobody is left out, and object member order is immaterial.
- **Printed names:** separately, for each key in the result, the printed name of section 9.
- **Marks:** separately, an object mapping each key in the result that has any mark (section 9) to its distinct marks in scalar order, so `same name` before `special` when both apply.

## 12. Document validity

A hub decodes each part strictly, on its own, once on receipt. A part that fails any check below is treated as absent, with its credits, acts and printed names, and reported; the other part is still used. The parsing checks act on the bytes, before any JSON parser builds objects (which would hide duplicate member names and the form of a number token).

- **Parsing.** The part is one JSON object. Malformed JSON, invalid UTF-8, a byte-order mark, lone surrogates (raw or escaped, anywhere), and duplicate member names within an object (compared after unescaping) reject the part. JSON whitespace around the value is allowed. The two parts are framed separately, so one can be rejected while the other is read.
- **Unknown fields** are ignored, but the parsing and number checks apply to every value in the part, listed or not: an unknown field holding `1.5` rejects the part.
- **Versions.** Both `format_version` and `norm_version` are present, and both are integers. A hub that follows this document supports versions 1 and 1, and discards and reports a part with any other, still using the other part.
- **Numbers.** A stored integer is a JSON integer token in signed 64-bit range, with no fraction, exponent or negative zero. Each edition count is from 1 to 2⁶³−1; only their sum over the part may reach 2⁶⁴−1.
- **Shapes.** Every listed field is present, even when empty.
  - A person row is exactly `[key, name, [spellings]]`. Two elements are invalid.
  - A Discogs entry is exactly `[person, null]` or `[person, [places]]`. One element is invalid.
  - A MusicBrainz list entry is exactly `[title, unit]`, a `c` entry `[person, [units]]`, and an `r` row `[list, {code: [[person], ...]}]`.
  - Keys, printed names, other spellings and stored titles are strings; only the hub's own raw titles may be null. JSON `true` and `false` are not integers.
  - A class code that is not one of the nine has entries of the same shape, checked the same way, and is ignored.
- **References.** Every index into `p`, `t`, `s` and `l` is in range, including in rows nothing uses (a sheet no edition names, an ignored class). Track places are the exception: section 2 ignores those out of range. An act need not be in `p`, and a unit in `c` need not occur in any list.
- **Lists.** A Discogs track list has no repeated title, and a part that has one is rejected. A MusicBrainz list may repeat a title, and a unit.
- **Uniqueness.** Keys are unique within each `p`. Nothing else need be: empty keys or names, repeated other spellings, and two `r` rows naming one list are all valid, the last combining by rule 2.3.
- **Trust.** Stored titles are taken as normalised, and the catalogue's order as given; a hub can't check either.
- **Empty evidence.** An empty sheet is valid and fills no class, as one whose people placement removes. A builder never writes one (section 13).

**The result has four distinct states for a person in a class,** which a hub and any format must keep apart: absent; present album-wide; present on a non-empty set of titles; and present on no titles (kept by the person vote with no title winning the track vote).

## 13. Building the parts

Two builders that follow this section give byte-identical parts from the same source tables. `conformance/builder.json` holds source tables with the exact bytes of their parts.

### 13.1 Source tables

The source is a set of tables whose values are all strings, with the empty string for none. The builder fixtures give them as JSON objects. Columns not named here are ignored, and an optional column a table lacks reads as empty.

- **Rows** are a multiset. Their order is immaterial, since every order the build depends on is stated below, and a repeated row counts each time it appears (section 13.7).
- **Identities are unique:** `discogs-release` `id`, `mb-group` `id` and `gid`, and `mb-release` `id` and `gid`. Two rows with one of them fail the build.
- **Decimal fields are canonical ASCII decimal strings,** `0` or a non-zero digit followed by digits; one that isn't fails the build. The decimal fields are:
  - `discogs-release`: `id`, `master_id` and each `artist_ids` element (these two may be empty);
  - `discogs-track`: `release_id`, `seq`;
  - `discogs-credit`: `release_id`, `artist_id` (may be empty);
  - `crosswalk-artist`: `discogs_artist_id`;
  - `mb-group`: `id`, `artist_credit`;
  - `mb-release`: `id`, `release_group`, `artist_credit` (may be empty);
  - `mb-credit-name`: `artist_credit`;
  - `mb-track`: `release`, `medium`, `position`;
  - `mb-release-rel`: `release`;
  - `mb-work-rel` and `mb-performance`: `work`.
  
  A Wikidata pair whose Discogs ID isn't canonical is ignored instead; Wikidata holds a few such values, which could match nothing.
- **Joins and order:** IDs join by exact string equality, and are ordered numerically. A row referring to a release, group, recording or work the part doesn't use is ignored.

- **`discogs-release`:** `id` (a decimal release ID), `master_id` (empty for a release with no master), `artist_ids` (the release's artist IDs, separated by `|`).
- **`discogs-track`:** `release_id`, `seq` (a decimal integer giving the line's place), `position` (as printed, possibly empty, as for a heading), `title`.
- **`discogs-credit`:** `release_id`, `track_pos` (empty for a credit on the whole release), `artist_id` (empty or `0` for a credit with no artist ID), `artist_name`, `role` (Discogs's role text), and optionally `credited_as` (the credited-as spelling, where the source has it).
- **`crosswalk-artist`:** `discogs_artist_id`, `mb_artist_gid`: MusicBrainz's links to Discogs artists.
- **Wikidata pairs:** (MusicBrainz artist MBID, Discogs artist ID), one for each pair of Wikidata's two ID properties on one item.
- **`mb-group`:** `id` (row ID), `gid` (MBID), `artist_credit`.
- **`mb-release`:** `id` (a decimal row ID), `gid`, `release_group` (the group's row ID), and optionally `artist_credit`.
- **`mb-credit-name`:** `artist_credit`, `gid` (the artist's MBID).
- **`mb-track`:** `release` (row ID), `medium` and `position` (decimal integers), `name`, `recording` (MBID), and optionally `track` (the track's MBID).
- **`mb-release-rel`, `mb-recording-rel`, `mb-work-rel`:** the relationships from an artist to a release (by row ID), a recording (by MBID) or a work (by ID): `type` (the relationship type's name), `attributes` (attribute names, separated by `|`), `artist` (MBID), `name` (the artist's name), `credit` (the credited-as text, possibly empty).
- **`mb-performance`:** `recording`, `work`: the works a recording performs.

### 13.2 Which releases

A part is selected by a Discogs master ID, by a set of lone Discogs release IDs (order and repeats immaterial), or by a release group's MBID (`gid`).

- **The Discogs part of a master** holds every release whose `master_id` is that master. For an album with no master, the catalogue names the releases (its rule for choosing them is the catalogue's own); a part of lone releases is built from those alone, ignoring IDs not in the tables.
- **The MusicBrainz part of a release group** holds every release whose `release_group` is the group's row ID.

**When nothing contributes, there is no part.** That is when no Discogs edition is kept (section 13.8; none of the releases has a classed credit, or none exists), or when the group isn't in the tables or its releases give no studio credit to `c` or `r`. A hub receives "a part, or none" (section 1). A part with no editions, or with no MusicBrainz credits, would give it nothing that none gives: its `p` would be empty, and acts only count when there are editions and MusicBrainz writers. So no empty document is stored.

Releases are taken in ascending numeric order of their ID, throughout.

### 13.3 A Discogs edition

Each release is one edition.

- **Its lines** are its `discogs-track` rows in ascending `seq`. Two lines of one release with the same `seq` fail the build.
- **Its track list** is `N(title)` (section 4) of each line with a non-empty position (or of every line, if none has one), in order, with later repeats dropped.
- **Each credit row** goes on the release if its `track_pos` is empty. Otherwise it goes on the lines its `track_pos` names (section 13.4), or on the release if no element of it can be read.
- **The credit's key** is its `artist_id`, unless that is empty or `0`; then it is `P(artist_name)` (rule 4.4). A key that comes out empty drops the credit.
- **The credit's spellings,** for linking names, are `P(artist_name)` and `P(credited_as)`, leaving out an empty one.
- **Its roles** are read from `role` (section 13.5); each role with a class gives the key that class.

**The edition's sheet,** per class and key:

- A credit on the release makes the key album-wide.
- A credit on lines gives it `N(title)` of each of those lines, whether or not the line has a position (a heading is found by its title, section 13.8).
- Within the edition, album-wide wins, and otherwise the titles are united (rule 2.3).

**Linked names.** Over every credit row of the part's releases (any role, classed or not), collect for each spelling the set of keys of credits whose key is an artist ID (non-empty, every character a digit, Python's `str.isdigit()`) and that have that spelling. A spelling with exactly one such key links to it.

In every sheet, each key equal to a linked spelling is replaced by the key it links to, all at once (a replacement is not itself replaced again), combining as rule 2.3 says. Then each distinct key is looked up once in the ID links (section 13.6).


### 13.4 Reading track positions

Here a **digit** is a character whose Numeric_Type is Decimal or Digit (Python's `str.isdigit()`), a **letter** one whose General_Category is `Lu`, `Ll`, `Lt`, `Lm` or `Lo` (Python's `str.isalpha()`), and whitespace is section 4's.

A position is compared normalised:

1. Case-folded (full folding), with all whitespace removed.
2. Every `.` or `-` that has a digit just before it and just after it, judged on the text before any of these replacements, becomes `-` (`1.12` reads as `1-12`).
3. Then, in each run of ASCII digits, leading zeros are dropped, though not the last digit (`1-03` reads as `1-3`).

The lines a normalised position `w` names, against the edition's normalised positions:

1. Every line whose position is `w`. A repeated position names all its lines.
2. If there are none, and `w` is one ASCII letter, optionally after `side` (`a`, `sidea`): every line whose position is that letter followed by a digit, then anything (`A1`, `A²`).
3. If there are still none, and `w` ends with a digit: every line whose position starts with `w` and continues with `-` or a letter (sub-tracks: `14` names `14-1` and `14a`).

`track_pos` is split at commas, and each element, trimmed, is read in turn. An empty element is skipped.

- **A line number,** an element that is all of `#` followed by one or more ASCII digits, is the line at that place among all lines, counting from 1. Line 0, a line past the end, or non-ASCII digits can't be read.
- **Otherwise,** the element is split at every `to` (ASCII letters, either case) with one or more whitespace characters on both sides, into ends, each normalised.
  - **One end:** the lines it names. If there are none and it contains `-`, the hyphen ranges are tried. At each `-` from the left, if the text before it names some line and the text after names some line, the element covers every line from the first line either names to the last, and no later hyphen is tried.
  - **Two ends:** if each names some line, every line from the first either names to the last. An empty end names nothing.
  - **Three or more ends** (two or more `to`s) can't be read.

The credit goes on the union of the lines all its readable elements name. An element that can't be read is skipped, the rest kept. If no element can be read, the credit is album-wide (section 13.3). A line with no position can be named this way (by `#`).

### 13.5 Roles and classes

**Splitting a role text.** Split it at each comma that is not inside brackets. A comma is inside brackets when, reading on from it, a `]` comes before any `[`. For each piece:

- **The role** is the piece with everything from its first `[` removed, together with any whitespace before that `[`, then trimmed. A piece whose role is empty is dropped.
- **The detail** is the text between the piece's first `[` and its last `]`, untrimmed, or empty if there is no such pair.

**Case.** Every match against a Discogs role text is in ASCII case only: the text is lower-cased A–Z to a–z, nothing else changes, and the patterns (all lower case) are then matched without flags. Word boundaries (`\b`) are section 4's. So `PRODUCER` is a producer, while `Maſtered By` (with a long s) matches no pattern. This is for Discogs only: MusicBrainz's type names and attribute tokens are compared verbatim (below), so `mix-DJ` is matched as written.

**The kind of a role.** Lower-case the role (ASCII), and take the first of these whose regular expression matches anywhere in it. These are written in the syntax common to Python's `re` and Rust's `regex`; `\b` is a word boundary as in section 4, and `$` matches only at the very end of the text (Python's also matches before a final line break).

1. other: `copyright|publish|attribution|sleeve notes|reissue|public relations|publicity|lighting|camera|^model$|cgi|copyist|concept by|booklet editor|score editor|screenwriter|handwriting|set design|^misc$|^other$|^band$|costume|director of photography|choreograph|luthier|instrument builder|script by|post.?production|adapted by|administrator|merchandis|^advisor$|abridged by|animation|cinematograph|collected by|commissioned by|^assemblage$|^equipment$|footage|gaffer|^grip$|librarian|scenograph|^tuner$|^vj$`
2. player: `\brecorder$|concert ?master|chorus ?master|choir ?master|lyricon`
3. engineer: `sound design|tracking|overdub|tape op`
4. design: `artwork|art direction|art by|design|photo|layout|illustrat|cover|paint|graphic|logo|letter|typograph|drawing|sleeve|package|packaging|collage|image|^art$|calligraph|lithograph|screen printing`
5. other: `a&r|a & r|manage|liner|booking|legal|coordinat|marketing|executive|supervis|translat|notes|film|video|direct|technician|tech\b|research|compil|contract|arrang|orchestrat|conductor|thanks|hair|stylist|wardrobe|make-?up|crew|author|creative|consult|representation|promotion|project|personnel|text`
6. producer: `produc`
7. engineer: `engineer|record|mix|master|lacquer|edit|sound|audio|balance|digital|transfer|assistant|protools|pro tools`
8. writer: `writ|compos|lyric|songwriter|words|music by|libret`
9. band: `^primary artist$`

If none matches, the kind is player.

**The class of a role,** given its role `R` and detail `D`, with `B` the text `R`, one space, `D` (formed once, from the original `R`; step 2 doesn't change it). "Matches" below means matches anywhere in the ASCII-lower-cased text.

1. **A pressing's own** (`x`) if *pressing* matches `R` (when `R`'s kind is player, writer or design) or `B` (otherwise). *Pressing* is `lacquer|\bcut\b|re-?master|reissue|transfer|restor|compil|liner notes|sleeve notes|booklet editor|research|pressing|direct metal|\bplated\b|curated by|proofread`.
2. Otherwise, if `executive|photo|publicity` matches `D`, read on with `D` in place of `R`, and take the kind of the new `R`.
3. **Producer kind:** business (`b`) if `assist|asst|coordinat` matches `B`, and producer (`p`) otherwise.
4. **Engineer kind:** mastering (`M`) if `master` matches `B`; else mixing (`m`) if `\bmix|remix` matches `B`; else a pressing's own (`x`) if `R` is `editor` or `edited by` and nothing more, `\bbook( editor| edited by)?$` matches `D`, and `audio|music|sound|digital|pro ?tools` doesn't match `D`; else recording (`r`).
5. **Other kind:**
   - player (`l`) if `arrang|orchestrat|conduct` matches `R`;
   - else business (`b`) if *business* matches `R`, where *business* is `manage|booking|legal|a ?& ?r\b|artists and repertoire|marketing|coordinat|executive|product manager|publicity|public relations|promotion|representation|administrat|crew|technician|\btech\b|merchandis|^advisor$|commissioned by|^equipment$|librarian|^tuner$`;
   - else no class.
6. **Design kind:** artwork (`a`). **Writer kind:** writer (`w`). **Player kind:** player (`l`). **Band kind:** no class.

**MusicBrainz relationship types.** Type names and attribute names are matched exactly, as whole strings (`attributes` split at `|`). A relationship with the attribute `executive` is business. Otherwise its type gives the class:

- producer: `producer`.
- writer: `writer`, `composer`, `lyricist`, `librettist`, `translator`.
- player: `instrument`, `vocal`, `performer`, `programming`, `performing orchestra`, `conductor`, `chorus master`, `concertmaster`, `arranger`, `instrument arranger`, `vocal arranger`, `orchestrator`.
- recording: `engineer`, `recording`, `editor`, `audio`, `sound`, `field recordist`, `balance`.
- mixing: `mix`, `remixer`, `mix-DJ`.
- mastering: `mastering`.
- a pressing's own: `lacquer cut`, `transfer`, `compiler`, `liner notes`.
- artwork: `photography`, `design`, `design/illustration`, `artwork`, `art direction`, `graphic design`, `illustration`.
- business: `artists and repertoire`, `legal representation`, `booking`, `instrument technician`.

Any other type has no class. (`chorus master` is a player here as on Discogs: no MusicBrainz type is matched by pattern.)

**The exceptions** at the head of the list are for roles that the patterns below them would put in the wrong kind:

- `chorus ?master`, `choir ?master` and `lyricon` are players: "Chorus Master" would match the engineering `master` and become mastering, and "Lyricon", a wind synthesiser, `lyric` and become a writer.
- `tape op` is recording. "Tape Op" matches nothing else and would be a player.
- `direct metal` and `\bplated\b` are a pressing's own: "Direct Metal Mastering By" would match `direct` and have no class, and "Plated By" would be a player.
- `costume`, `director of photography`, `choreograph`, `luthier` and `instrument builder` have no class: "Costume Designer" and "Director Of Photography" would match artwork's `design` and `photo`, and the other three would be players.
- `script by`, `adapted by` and `post.?production` have no class: "Script By" (a spoken-word or video script) and "Adapted By" (a writing role in Discogs's list) would be players, and "Post Production" would match `produc`. "Producer [Post Production]" is still a producer: kinds are read from the role, not its detail.

**Work that isn't music.** A role that no pattern matches is a player, because instruments have too many names to list. The patterns therefore name the roles in Discogs's credits that aren't music at all, or those would fill the players' class and keep the band out. Each goes where the work most like it goes:

- **Artwork:** calligraphy, lithography, screen printing and "Art".
- **A pressing's own:** curators and proofreaders, beside compilers and booklet editors, and the editors of a book.
- **Business:** administrators, merchandising, advisors, commissioners, equipment, music librarians and tuners, beside coordinators, crew and technicians.
- **No class:** abridgers, animators, cinematographers, collectors, footage, gaffers, grips, scenographers and VJs, as camera operators, set designers and adapters have none. "Assemblage" has none either, because it names the making of a sleeve and that of a master tape.

A pressing still comes first, so "Administrator [Reissue A&R Administration]" is a pressing's own. "Created By" stays a player: it names whoever made the music as often as not.

Other doubtful patterns are left as they are (section 14).

### 13.6 ID links

A Discogs key becomes a MusicBrainz artist MBID by ID links alone, never by name:

1. If `crosswalk-artist` links the key to exactly one MBID, it becomes that MBID.
2. If it links the key to none, and the Wikidata pairs link it to exactly one, it becomes that one.
3. Otherwise (two or more in the source consulted) it stays as it is.

The crosswalk, where it names anyone, is never overruled. The lookup is on the key's text, whether it came from an artist ID or a printed name.

### 13.7 Spellings and printed names

These rules apply to both parts.

**A credit's spelling** is its credited-as spelling where the source supplies one (non-empty `credited_as` on Discogs, non-empty `credit` on MusicBrainz), and otherwise the artist's name (`artist_name`, or `name`). Discogs's monthly dump has them (`<anv>`), but a database made from it may not, so `credited_as` is an optional column. Discogs's list of an artist's name variations is not carried in a part.

**Discogs's numbering suffix.** First the credit's spelling is chosen, as above: `credited_as` if non-empty, else `artist_name`. If it ends with one space (U+0020), `(`, one or more ASCII digits and `)`, that one ending is removed, and only one: `Quayman (2)` is `Quayman`, and `A (2) (3)` is `A (2)`. A spelling the removal leaves empty is counted as the empty string, without falling back to the other spelling. Discogs adds the suffix to tell apart artists of one name; it is not part of the name. MusicBrainz spellings are taken as they are.

- The cleaned spelling is the one counted below, so it is the printed name and the other spellings, and two spellings that differ only by the suffix count as one.
- Keys, links and scopes don't change. A key from an artist ID is the ID, and one from a name was already `P(artist_name)`, which drops the suffix.
- People are never joined because their cleaned spellings agree. Two artists Discogs tells apart only by the suffix keep their two keys, with one printed name, and the hub marks them where both are in a result (section 9).

**The population** counts each source credit row of the part once, before editions are grouped or scopes merged, whatever its role, and whether or not its credit is later dropped:

- A row on three tracks still counts once.
- Two identical rows count twice.
- A row whose final key is empty is not counted.
- The spelling is counted as it stands, even an empty one.

Rows are grouped under their final key:

- **Discogs:** every `discogs-credit` row of the part's releases, including releases left out for having no classed credit. Its final key is the one after linked names and ID links.
- **MusicBrainz:** every relationship row of the part's releases, of each distinct recording on their tracks, and of each distinct work those recordings perform. A recording's rows count once however many releases have it, and a work's once however many recordings perform it. That counts every type, including those with no class or a non-studio class.

**A person's printed name** is the spelling their rows in the population use most. On a tie, it is the first by Unicode scalar value.

**Their other spellings** are the remaining distinct spellings of their rows, in scalar order, or `[]`.

### 13.8 The Discogs part

1. **Editions** are taken in ascending release ID. An edition whose sheet has no class at all is left out. If every edition is left out, there is no part (section 13.2).
2. **Places.** Within each class of an edition's sheet, entries are combined per final key, as rule 2.3 says. Two Discogs artists joined to one MBID become one entry, album-wide if either is, else on the sorted distinct places of both. A title's place is its index in the edition's track list, found by title, so a heading whose title is in the list takes that place; a title not in it has place −1, kept as written.
3. **`t`:** distinct track lists, in the order of the first edition (of those not left out) that has each.
4. **`s`:** distinct sheets, in the same order. A sheet is identified by its encoded entries, −1 places included.
5. **`e`:** one row per (track list, sheet) pair, with the number of editions that have it, sorted by track list, then sheet. A count past 2⁶³−1, or a total past 2⁶⁴−1, fails the build.
6. **Entries** within a class are sorted by person index. Classes with no entries are left out.
7. **`p`:** exactly the keys the entries use, sorted by key in Unicode scalar order, with their printed names and other spellings (section 13.7).
8. **`a`:** the distinct artist IDs of every one of the part's releases (left-out editions included), leaving out empty ones and `0`. Each remaining ID is looked up once in the ID links (section 13.6), as a person's key is, and the distinct resulting keys are sorted in scalar order. Two IDs can resolve to one MBID, which then appears once. Acts and people are then in one key space, so section 8 can recognise a linked act among the people.

### 13.9 The MusicBrainz part

1. **A release's track list** is the sequence of (`N(name)`, recording) for its tracks, ordered numerically by medium, then position, then by track MBID (empty where the source has none), `N(name)` and recording MBID, each by scalar value.
2. **`l`:** releases with identical sequences share a list, repeats and all. Lists are sorted by the number of releases with them, most first, then by the lowest release row ID among them.
3. **Units:**
   - The distinct recordings in the lists and in the credits, numbered from 0 in ascending order of recording MBID (as a string, by scalar value).
   - A list entry is `[title, unit]`.
4. **`c`:**
   - For each distinct recording on the part's releases, take its relationship rows and those of the works it performs. Each row whose class is a studio class gives (class, artist) that recording's unit.
   - One entry per class and artist, with sorted distinct units. Entries within a class are sorted by person index, and classes with no entries are left out.
5. **`r`:**
   - For each list, the relationship rows of the releases that have it, where the class is a studio class.
   - One row per list that has any, in ascending list index. Each class holds its distinct people as `[person]`, in person-index order, and classes with none are left out.
6. **`p`:** exactly the artists `c` and `r` use, sorted by MBID in scalar order, with their printed names and other spellings (section 13.7).
7. **`a`:** the distinct artist MBIDs of the `mb-credit-name` rows of the group's `artist_credit`, in scalar order.
8. **No part** if the group isn't in the tables, or `c` and `r` would both be empty (section 13.2).

### 13.10 The bytes

A part is written as compact JSON, encoded as UTF-8:

- **Layout:** no whitespace between tokens, no byte-order mark and no trailing newline.
- **Objects:** member names sorted by Unicode scalar value.
- **Integers:** in decimal, with no leading zeros and no negative zero.
- **Escapes, in strings:**
  - `"` as `\"`, `\` as `\\`.
  - The controls U+0008, U+000C, U+000A, U+000D and U+0009 as `\b`, `\f`, `\n`, `\r` and `\t`.
  - Every other character below U+0020 as `\u00xx` with lowercase hex digits.
  - Nothing else escaped: not `/`, not U+007F, not U+2028 or U+2029, not any non-ASCII character.

Python's `json.dumps(part, ensure_ascii=False, sort_keys=True, separators=(",", ":"))`, encoded as UTF-8, writes exactly this. So does Rust's `serde_json` (1.0.157) for strings. Both were checked over every code point, and `serde_json` sorts member names when maps are `BTreeMap`s. `conformance/bytes.json` holds a golden case.

## 14. Known limits

These are known, and none is specified here.

- **A version after a dash** is not recognised (section 4): `Song - Live` is a different title from `song`, and may still match it by spelling or place.
- **One edition is not enough for the fill.** Step 4 of section 8 asks for two editions. Asking for one fills more empty classes, but it runs before MusicBrainz's last resort (step 5), so it replaces better evidence, some of it from editions none of whose titles matches the hub's.
- **"Supervised By" has no class.** On some records it is the producer's credit, and on others it is a soundtrack's music supervisor or the supervisor of a reissue. The role alone does not tell them apart.
- **A compatible vote takes a class outright.** In a studio class other than writer, MusicBrainz's credits come only if neither vote names anyone (step 5), even when MusicBrainz credits a person's specific recording and the editions don't.
- **The studio fallback can borrow a reissue's credits.** If nobody is named after step 3, step 4 votes over every edition, reissues included.
- **The act step** narrows an act only on titles MusicBrainz's named writers cover, but it can't tell a co-writer from a band. An act who co-wrote a track with the writer MusicBrainz names loses that track. A band whose members MusicBrainz names on only some titles keeps the others.
- **Doubtful role patterns.**
  - "Text By", "Adapted By" and "Translated By" are writing roles in Discogs's own list, and have no class here, while MusicBrainz's `translator` is a writer. Whether to class them as writers is open.
  - "Music Director" and "Directed By" are often a conductor, and have no class.
  - "Sounds" and "Audio Generator" are recording, though they may be instruments. "Sound Designer" is recording.
  - A role that no pattern matches is a player, so a new name for work that isn't music is one until section 13.5 lists it.
- **Role qualifiers are left out.** Discogs's bracketed detail ("Guitar [Lead]", "Vocals [Backing]") is not part of a role (section 15.1). Counting "Guitar [Lead]" and "Guitar [Rhythm]" as two roles would split the votes for "Guitar". Qualifiers would be a separate vote beneath a surviving role.

### 14.1 Titles that collapse to one key

`N` deletes trailing brackets that hold no version word, and the hub's list and every Discogs list drop later repeats. So distinct tracks can share one key:

- `Interlude (Part 1)` and `Interlude (Part 2)` both normalise to `interlude`, and the second is dropped.
- Two recordings with the same raw title always share a key.

**The options**, none chosen:

1. Keep distinguishing bracket text in `N` where two titles of one list would otherwise collide. Then define what happens when only one side (the hub's list or a stored one) keeps it, and keep the version barriers.
2. Separate a track's identity from its match key. Match titles by key as now, but place credits by the track itself: its position in the list, and on MusicBrainz its recording, which units already distinguish. That needs a defined notion of track identity in both parts and in the hub's list, and a format change.
3. Leave it, as this document does.

Section 4 is unchanged until one is chosen and tested.

## 15. Extensions: role detail and edition identity

A part may carry two extensions, each optional and independent: **role detail**, the roles behind each credit, and **edition identity**, the releases behind each edition row. Both use fields section 12 treats as unknown, and split entries and sheets in ways section 2's decoding already combines. So a hub that follows sections 1 to 13 alone reads an extended part and gives exactly the same result. The class vote is unchanged: it never looks at a role.

The atlas carries role detail (sections 15.1, 15.2 and 15.5). It does not carry edition identity (sections 15.3 and 15.6), which is worth its size only once a hub can know which release a listener owns. The fixtures of both are in `conformance/detail.json`.

### 15.1 Role detail in the Discogs part

- **A role string** is the role of a piece of a credit's role text, as section 13.5 splits it: everything before the piece's first `[`, trimmed, as written. A role is stored only for a piece that gives a class, under that class. The bracketed detail is not stored (it has some 40 times as many distinct strings as the roles alone), and case is kept: ignoring it would merge hardly any.
- **`R`:** the part's distinct role strings, in scalar order: only roles some entry uses. Role strings are compared exactly, without folding or Unicode normalisation.
- **Entries split by role.** Within an edition's sheet, each person in a class has, for each role, a scope: album-wide if any credit with that role is, else the union of their places (section 13.8). Roles with the same scope share one entry. A person's entries in a class are sorted album-wide first, then by places (compared as lists), then by role indexes; entries are sorted by person index first, as before. Decoding them by rule 2.3 gives the sheet of section 13.8.
- **`sr`:** parallel to `s`. For each sheet, an object with the same class codes, each an array parallel to that class's entries, each element the entry's role indexes into `R`, ascending and not empty.
- **Sheets** are identified by their entries and their roles together, so two editions with the same people and different roles have two sheets, and two `e` rows.

### 15.2 Role detail in the MusicBrainz part

- **A role string** is a relationship's type, followed by `": "` and its attributes joined by `", "`, if it has any: `instrument: bass guitar`, `vocal: lead vocals`, `instrument: additional, guitar`. Empty attribute tokens are left out, repeated ones are kept, and the attributes are sorted by scalar value. Types and attributes are otherwise verbatim. Identical rendered strings are one role, even if they come from different attribute lists: an attribute containing `", "` could render like two.
- **`R`:** the part's distinct role strings, in scalar order, as in section 15.1.
- **`c` entries split by role:** units are united per class, person and role across every recording and work, and then, for each class and person, roles with the same set of units share one entry. Entries are sorted as Discogs entries are, with units for places. **`cr`** is parallel to `c`, with each entry's role indexes.
- **`r`** keeps one entry per person. **`rr`** is parallel to `r`: for each row, an object with the row's class codes, each an array parallel to that class's entries. Each element is the person's distinct roles across every release sharing that list, as role indexes.

### 15.3 Edition identity in the Discogs part

- **`ei`:** parallel to `e`. For each row, the Discogs release IDs of the editions behind it, as integers, ascending, written as the first ID and then each ID's difference from the one before. Its length is the row's count.
- **`en`:** the IDs of the part's releases left out for having no classed credit (section 13.8), written the same way, `[]` if there are none.
- **Range:** every release ID written is from 1 to 2⁶³−1. A builder whose selected releases include an ID outside that range fails the build, as section 13.1 fails one for a non-canonical decimal.
- **Decoding:** each `ei` row and `en` start from zero on their own. Every value is a positive integer, and the running sums are checked in signed 64-bit arithmetic: an overflow, or a decoded ID appearing twice anywhere in `ei` and `en`, is invalid.

### 15.4 Validity

**Section 12 comes first.** Its parsing and integer checks apply to these fields as to any unknown field, and a failure there rejects the part.

Then the two groups are checked independently:

- **The role group** is `R` with `sr` on Discogs, and `R` with `cr` and `rr` on MusicBrainz. **The edition group** is `ei` with `en`.
- **Presence:** all of a group's fields absent means the extension is off. Some present but not all is malformed.
- **Alignment:** `R` holds distinct strings in scalar order. A builder writes only roles some entry uses (section 15.1), but a hub accepts an `R` holding strings no entry refers to, as section 12 accepts rows nothing uses. At each parallel level the arrays have equal lengths and the objects identical class sets. Every role list is non-empty, strictly increasing, and holds valid zero-based indexes into `R`.
- **The edition group** follows section 15.3: each row as long as its count, positive values, no overflow, no ID twice.

A malformed group is dropped and reported. The other group, and the part with its classes, stay in use: a bad `ei` keeps sound role detail, and the reverse.

### 15.5 The detail a hub shows

For each person in a class's result (section 8), the hub shows roles from the source whose scope won section 8's final laying-over for that person and class:

- **The compatible vote** (step 2). An act narrowed at step 3 keeps this source. Its evidence is the compatible editions that credit the person in that class after placement (section 6).
- **The fill** (step 4). Its evidence is every edition that credits them in that class after placement.
- **MusicBrainz** (steps 1, 3 and 5). Its evidence is MusicBrainz's credits on the chosen list (section 7): every role of the person's placed recording credits, on the titles their units map to, and of their release credits, album-wide.

If the winning evidence carries no roles for the person (the part has no role group, or it was dropped), the person shows the class only. The hub never falls back to the other source.

**Which roles.** For a person from Discogs's editions, a role is shown if it is on **at least half** of those editions (`2 × count ≥ total`). Each edition counts with its multiplicity: once for the person in the class, and at most once per distinct placed role. A role reaching exactly half is shown. For a person from MusicBrainz, every role of the evidence is shown.

**Scopes.** Each shown role's scope is the union of its placed scopes over the editions that have it, album-wide winning, then limited to the person's scope in the result:

- A person on bass on tracks 1 to 5 and guitar on track 6 shows "bass" on those five titles and "guitar" on the sixth.
- A role whose scope is empty after that limiting is dropped.
- If the person's own scope in the result is empty (kept with no titles), their shown roles are kept, with no titles.
- A person left with no role shows the class only.

**Output.** People with no shown role, and classes with none, are left out of the detail. Keys, role strings and titles are each sorted by scalar value.

The roles are shown as written. How a display words them ("Example Player: guitar, keyboards, producer") is its choice.

### 15.6 An owned release

When the hub knows the listener's exact Discogs release, with a sound edition group:

- **If the release is in a row of `ei`,** that row's sheet, decoded against its track list and placed on `H`, replaces all four pressing classes: a pressing's own (`x`), mastering (`M`), artwork (`a`) and business (`b`). Their role detail comes from that row alone, by section 15.5's scopes. The studio classes stay section 8's. Marks (section 9) are recomputed over the keys then shown.
- **If it is in `en`,** Discogs has no classed credit for it. That is not evidence that the pressing credits nobody, so section 8's result stands, and the hub reports that the owned release has no credits on file.
- **Otherwise** (an unknown ID, or no edition group), nothing changes.
