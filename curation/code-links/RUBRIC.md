# Reading links between an album and a Discogs entry

Each card shows one record as MusicBrainz has it (`MB`) and one to five Discogs entries (`A`, `B`, …). Decide what each entry is to the MusicBrainz album. How the pair was found says nothing: judge the two records.

**The question: is the Discogs entry, taken as a whole, the same record as the MusicBrainz album?** An entry can be one release or a master with many editions, and the card shows one of them, with a long track list cut short. An album in MusicBrainz takes in every edition of one record: any country, year, label, format or language, remasters, bonus tracks and deluxe versions.

| Answer | When |
|---|---|
| `same` | It is the same album, EP or single, in any edition |
| `holds` | The Discogs entry has the whole MusicBrainz record inside it as a unit, along with other records: a set, box or two-for-one, or a master whose editions are mostly another record |
| `part` | The reverse: the Discogs entry is one disc, side or volume of the MusicBrainz record |
| `related` | Another record by the same artist or in the same series, or the album a single comes from, or a single, sampler or selection from the album |
| `different` | Nothing to do with each other |
| `unclear` | The card does not settle it, even with what you know |

## First ask what kind of record each side is

- **A single, sampler, selection or EP drawn from an album is `related` to the album,** in both directions, even if the names are the same and every one of its tracks is on the album. An edition of the album cut to fit a format is `same`.
- **Editions of one single are `same`** with other B-sides, edits, lengths or mixes. A record given to a remix, a new recording or a later set of versions is `related` to the original, and `same` only as editions of itself. The bill may stand in the title, in a note or only in the track list. A plain edit or extended mix of the single is `same`.
- **A short list is an incomplete listing only if something shows it:** it is an unbroken run from the start of the longer one, or whole discs are missing under the set's own name, or another edition on the card has the full list. The same name alone does not show it, and neither does a track the longer list lacks. A run from the start shows nothing if the short record is a single or a selection of its own. If a selection and an incomplete listing are equally likely, answer `unclear`.
- **Compilations are the same by what is on them,** not by name. Compare the selection, its order and the versions, in both directions. "Best of", "Greatest Hits" and "Various Artists" carry no weight, and neither do a few shared hits. Two selections by one artist or for one film are `related`. A local edition of a numbered compilation may swap some songs and is `same` if long runs agree. A continuous mix and the same tracks unmixed are `related`.
- **Volumes are different records,** and so are concerts, orchestras and soloists. If one side names no performer, let lengths, label and year decide.
- **Another artist's cover or remake of a whole record** is `related`. So is a music video by itself to the single. A film sold with its complete soundtrack `holds` it.
- **Unofficial releases** follow the same rules: the same programme from the same show is `same`; another concert or another selection from the same tapes is `related`.

## Then compare the content

- **Compare the same stretch once.** A symphony may be one row or four, a medley one row or ten, an audiobook five discs or a hundred parts. Use a heading's time or its parts' times, never both, and leave out extras. A total that covers only some of the tracks contradicts nothing.
- **`*` marks a title that is on both sides, `~` one that differs only by words in brackets,** such as another mix. Each row is matched once, by spelling. Read the versions all the same. A missing mark may be a translation, a typo or a heading.
- **`Untitled`, `Track 1`, `Side A` and `Chapter 3` say nothing.** Look at the reader or cast, publisher, language, abridgement, session and lengths. If several productions are possible, answer `unclear`.
- **Use what you know of music and languages.** Titles may be translated or written in another script, and artists named by the composer on one side and the performer on the other.

## Which edition counts

- **The album counts, not only the release on the card.** MusicBrainz sometimes files each disc of a set as a release of its own under one album. If the album has the set's name, or its other releases are the other discs, the set is `same`.
- **A card may show an entry a second time,** in the two editions that fit best. The question stays the same: what is the whole entry to the whole album?
- **On the Discogs side the entry's other editions count too,** if they are the same record. An alternate title or a track count alone does not show that they are.
- **A disc of a set.** `holds` is for a record with a name and an album of its own inside a set. That includes a MusicBrainz album that is one disc by its own name, such as *Best Of, CD 1*. An extra disc that belongs to a special edition of the same album is `same`.
- **A split or a coupling** is `same` if both sides are the whole record, `holds` if the album has only one half. Another song on the B-side does not make a single a split.

## Four checks before you write `same`

Most mistakes happen where the release on the card fits perfectly and the answer is still not `same`. Do these checks for every entry before you answer `same`. Each of them can overrule a perfect match of tracks, catalogue number and barcode.

1. **Is the entry mostly another record?** Discogs often files different records under one entry, such as a remix single under the original, or Part One and Part Two. Look at the end of the entry's first line for `one of N editions of: …`, and at the line `other editions (tracks): …`, which counts them by title and number of tracks: `Church (12) ×7` is seven editions. If most of the entry's editions are this record, it is `same`, whatever else was filed with them. If most are another record, or no record has most of them, it is `holds`, however well the release shown fits: `same` would give the album the credits of all the others. An example: the album is *Church (Remixes)*, and the entry says "one of 10 editions of: Church, 2007", with seven other editions called *Church*. That is `holds`. If the card does not show what most of them are, answer `unclear`. Editions that differ only in country, format, spelling, bonus tracks, B-sides or, for a single, mixes are the same record.
2. **Is the MusicBrainz album bigger than this release?** `(album: …)` after the title and `the album's other releases (tracks): …` show whether it is one disc or volume of a larger album, or whether the album mixes different records. If Discogs has only that disc, volume or record, and most of the album's releases are something else, the answer is `part`.
3. **Is the Discogs release bigger?** If it has other whole records on it beside this one, the answer is `holds`.
4. **Is one side a remix package, a sampler or a selection of the other?** Then the answer is `related`. That is for an entry without any edition that is the album. If one is, but most are not, it is check 1.

## What to write

One line for every entry on every card, with tabs between the four parts:

```
123A	same	same 12 songs, Discogs in Japanese	sure
123B	related	single from this album	unsure
```

The reason is at most ten words. If one of the four checks decided it, begin with its number: `1 only one of 10 editions is the remixes`. Skip nothing, write no other lines, and do not guess: `unclear` is a proper answer when the evidence is thin.
