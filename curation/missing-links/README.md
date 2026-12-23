# Links made without a reader

270,000 albums in MusicBrainz have a counterpart on Discogs that no URL, no shared code and no reader ties them to. The compiler finds them in steps, from the safest down (`link_steps.rs`). A step links an album and an entry if its test lets the pair through, neither has a link by then, and each is the other's best match. If two albums fit an entry equally well, it gets none.

`compile` and `code-links` list these links in `new_links.tsv`, with the step and the two releases that fit best. In the atlas, an album's `dl` says `link_step_a` and so on.

| Step | What must agree | Links, December 2026 |
|---|---|---|
| A | Artist, title and number of tracks; all track titles or all lengths, and four in five of the other | 124,711 |
| B | Artist, title, number of tracks and every track title, where no lengths are known and the years are not apart | 25,380 |
| C | Artist, tracks and lengths, with the title written differently or the years apart | 45,382 |
| D | The tracks and their lengths, with only the artist or the title | left out |
| E | Artist, title and year, and half of the track titles, or no track list on one side | 75,006 |

## How the steps were judged

Nobody reads these links, so each step had to pass an exam before it went in. The marks were written down before a card was drawn.

- **The cards.** 3,000 links, drawn by hash from the list that the compiler wrote. No album was among them that had been looked at while the steps were made.
- **The mark.** A step passes with at most one wrong link among its cards. One that misses is left out as it is and not repaired.
- **The reading.** GPT-6.3 Astra read every card once, by the rubric of that day and without knowing the steps. (It still let an entry that mixes records evenly count as the same. The [rubric](../code-links/RUBRIC.md) of today does not.) Whatever it did not call `same` was read twice more, by a new session of it and by Claude Fable 5.2, together with the first 300 that it did, and neither was told which were which. A link is right if two of its three readings say `same`.
- **The check on the reader.** 200 known cases were hidden among the cards, 100 right and 100 wrong. A reading counts only if the reader accepts at most 3 of the wrong ones and refuses at most 3 of the right ones.

The first exam did not count: the reader accepted 8 of the 100 wrong pairs. Seven of those were one record with a disc or bonus tracks missing on one side, which the rubric calls `same`, so the key was at fault. The second exam had new cards and a new key, in which two more readers had to agree on every pair. There the reader accepted 1 of the 100 wrong ones and refused none of the right ones.

| Step | Cards | Wrong | | At 95%, at most |
|---|---|---|---|---|
| A | 1,100 | 1 | passes | 1 wrong in 230 |
| B | 350 | 1 | passes | 1 in 73 |
| C | 450 | 1 | passes | 1 in 94 |
| D | 450 | 3 | left out | |
| E | 650 | 1 | passes | 1 in 136 |

The bounds are one-sided and exact, raised by the share of wrong pairs that the reader accepted. All four together: about 400 wrong links of 270,479, with a 95% range of about 110 to 1,460. None of the 300 links that were read again although the first reader had called them the same turned out wrong.

## The wrong ones that were found

| Step | Album | Entry | |
|---|---|---|---|
| A | `4bd76153-7dc6-4d6e-9a4c-50d89813d6cd` | `dm:4201530` | One half of a split |
| B | `e66c8700-7668-4c16-a4b2-2d78b41f8227` | `dr:36919107` | The conductor recorded the work several times |
| C | `5b15ca1f-3eb4-4aad-9e1b-f5afdf29242b` | `dm:1579295` | The entry is mostly a two-for-one |
| E | `0fecdd1e-fecf-4db7-b938-3d9d3e6cc8b9` | `dr:10831978` | One is mixed and the other is not |

They are still in the atlas, since the list is what was examined. The monthly list does not have them, so they have to be refused in `verdicts.tsv` by hand.

## Changing a step

- **The tests are frozen as they were judged,** and so are the keys they compare (`link_keys.rs`). A change there makes links that nobody has judged, and needs an exam of its own with new cards.
- **To put D back,** it has to pass one, too. Until then what D would have linked stays without a link, and no later step takes it (`LEFT_OUT`).
- **The marks cover the list of December 2026.** The steps make some 2,900 more links each month, and nobody examines those. The [measurement of a whole build](../measure/README.md) has them as a group of their own.
