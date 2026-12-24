# Reading the links between albums and Discogs entries

A barcode or catalogue number shared by a MusicBrainz release and a Discogs release is often a coincidence or a typo. The compiler's rule (`code_links.rs`) settles the clear cases from titles, track lists and lengths. The rest are read, and `verdicts.tsv` holds what the readers decided.

"The mirror" is a PostgreSQL copy of MusicBrainz and Discogs, which [docs/BUILDING.md](../../docs/BUILDING.md#the-mirror) describes. "The hub" is the server that reads the atlas.

**The rubric became stricter on 23 December 2026.** Until then an entry that mixes records evenly, such as Part One and Part Two under one master, was read as `same` if one of them was the album. Now it is `holds`. The verdicts from before stand until they are read again.

A verdict goes before the rule, whatever links the two: a code, a URL, the derived linker, or nothing yet. The monthly list holds only links by code that the rule leaves in doubt, whatever takes over from a refused link, for the album or for the entry, and what was read before and has changed.

## Once a month, after the mirror has loaded the new dumps

Run from the top of the repository, with the libpq variables set for the mirror (`PGHOST` and so on), and `/tmp/links` or any other folder outside the repository for the files in between.

1. **List what needs reading.** `verdicts.tsv` in the new folder is the same file brought up to date with the mirror. The folder must not be the one that holds the input.

   ```bash
   cargo run --release --bin atlas-compiler -- code-links --code-link-verdicts curation/code-links/verdicts.tsv --out-dir /tmp/links
   ```

   Look at `verdicts_unplaced.tsv` too. It has each `same`, and each refusal by two vendors, whose releases are gone with nothing left to say where they went.

2. **Write the cards.**

   ```bash
   curation/code-links/make_cards.py /tmp/links/code_links_to_read.tsv /tmp/links/read1/cards
   ```

   A verdict covers the whole album and entry. So if the pair on the list shares less than 80% of its titles, and two other editions share over 10 points more, the card shows those as well. The fingerprints are still those of the pair on the list: if only the other two change, nobody is asked again.

3. **Have a model read them.** Give the reader `RUBRIC.md` and one `cards-NNN.txt`, and nothing else. Try a model on cards with settled answers first, above all on entries that hold several records. Do not show `cards/key.tsv` or anyone else's answers. The answers go in `/tmp/links/read1/<vendor>-<model>/NNN.tsv`, such as `claude-opus/001.tsv`.

4. **Merge the answers.**

   ```bash
   curation/code-links/merge_answers.py /tmp/links/read1 --verdicts /tmp/links/verdicts.tsv --disagree /tmp/links/disagree.tsv --doubtful /tmp/links/doubtful.tsv
   ```

   `disagree.tsv` has what one reader cannot settle: whatever would overturn the rule, an earlier `same` or a link by URL. Make cards from it in `read2/cards`, have another model of the same vendor read them, and merge `read1` and `read2` together. What is left then is mostly links by URL, some 20 cards a month. They need a model of another vendor, in the same way. A link that is not settled keeps the verdict it has. A person decides about those in `doubtful.tsv`. They stay linked, as `unclear`, and are not listed again until something changes, so keep that file.

5. **Copy `/tmp/links/verdicts.tsv` over `curation/code-links/verdicts.tsv` and list again.** Refusing a wrong link can leave the album with another that nobody has read. Repeat from step 1, in a new folder, until the list is empty or not worth it.
6. **Look at the diff of `verdicts.tsv` and open a pull request.** Then compile with `--code-link-verdicts curation/code-links/verdicts.tsv`.

## What a verdict does

| Verdict | Link |
|---|---|
| `same` | Kept, or made if nothing else links the two |
| `holds`, `part`, `related`, `different` | Refused |
| `unclear` | Left to the rule, and not listed again until something changes |
| `edition` | The album is this one release. Its master is refused |

An album has its Discogs credits from one master, or from its releases without a master. An entry's old address opens one album. For both, links by URL or code go before those that only a reader made. If several albums share a release of a master, its address opens one whose pair the rule keeps by itself, before one that only a reader keeps. A release without a master gives its credits to every album it was read as.

**A link by URL is protected.** Someone put it there on purpose. It goes only if readers from two vendors say it is another record, and one of these holds:

- **A better entry is known.** The album was read as another entry, and has its credits from there, or that entry's address opens the album. The script names the entry in `better` (`dm:<master>` or `dr:<release>`).
- **The entry's own album is known.** Another album has a `same` on it, read on two releases as they are today.

Both the script and the compiler check this. If neither holds, or no longer, the link comes back as if no one had refused it, and the pair is listed as `refused, but now has a URL`.

**When a record changes.** `mb_print` and `dc_print` are fingerprints of the two releases a verdict was read on: the title and the track titles in order. They leave out MusicBrainz data tracks and Discogs rows without a position, and ignore case, accents, punctuation, spaces, a leading "The", `&` against "and", and a number in brackets at the end. Lengths, labels and artists are not compared.

**A verdict holds as it was read:** for its two releases, their album and entry, and their fingerprints. It covers every release pair of that album and entry. Where several meet, one `same` keeps the link. When any of this changes, the link is listed as `read before`, as long as the crosswalk or the credits still tie the two together. Until it is read:

- **`same` keeps its link.** It follows its two releases to another album or master. It does not count as a sign of which album the entry is.
- **A refusal stays with its album and entry,** or goes with its two releases if one of those is merged away. It stands only while something better is known: the album was read as another entry, which reaches it, or the entry is surely another album. So a wrong link does not push a right one aside just because its record was edited. Without that, the link goes back to the rule. A link by URL still needs what it needed at first.
- **`unclear` lapses.**

If a release is gone, or no longer where the verdict is, another release of that album or master stands in. `verdicts.tsv` from step 1 has every verdict under today's names. What has to be read again has fingerprints that start with `?` there, and a reading replaces it.

While a refusal stands, the compiler's own matching cannot bring the link back either.

If a release and its album or master both disappear between two runs, the mirror does not say what they were merged into. That verdict is only reported in `verdicts_unplaced.tsv`, and its row has no fingerprints. Look the pair up by hand, then correct the row or delete it.

The script takes no cards from before a verdict's records changed. If it stops with "list again", start over from step 1.

A `force` in `--link-overrides` stops a `compile` if a `same` links its album or entry. The monthly command uses no overrides.

**`holds` and `part` are refused,** because a set also has producers and engineers of other records, which the hub would show for the album. The album still gets the credits on its own tracks (`set_credits.rs`), but only from the release in the row's `dc_release`, and not while the row has to be read again. So read, and write down, the release of the set that shows the album best: with its tracks, their lengths and their credits. Only one row counts for an album and entry, so a better one has to replace the old one.

**An album can be one edition of an entry.** Discogs often files a remix single under the original single, as one more release of it, and MusicBrainz has it as an album of its own. Readers answer `holds` for such an entry, and that alone would also close the address of the right release. An `edition` row says that the album is one release. Its entry is `dr:<release>`, whatever master the release has.

- **What the album has.** Its credits, genres and styles come from its editions, and their addresses and barcodes open it. It has nothing from any master, and from other releases without one only what was read as `same`. For every other album the entry stays whole.
- **What it is about.** The release, and not its master. Nothing has to be read again if Discogs gives the release another master or none, or changes the rest of the entry.
- **The other releases.** Each release of that master that the crosswalk pairs with the album is listed as `new edition`, on a card that shows it by itself. If readers of two vendors answer `same`, the script writes `edition`. Any other answer refuses the album that release alone, as long as it has an edition in the same master. Without one it refuses the whole entry, and is read again.
- **How to split an entry.** In the new folder's `verdicts.tsv`, delete every row that the album has on the whole entry, whatever its releases: a `same` there would go before the edition. Write one by hand instead, for the release that is the album: `edition`, the readers of two vendors who answered `holds` by check 1 of the rubric, and `?` for both fingerprints. Then list again. The release must be on the list now, with the others that the crosswalk pairs with the album, and is read like anything else. If the readers do not confirm any, go back to the file as it was. If another album was refused the entry only because it was this one's, that link comes back and is listed, too.
- **When it ends.** If Discogs merges the release away, `verdicts_unplaced.tsv` has the row, and the album goes back to what the crosswalk says, often the whole entry. So look at that file every month. A `same` on the whole entry goes before its editions.

**Links beside an album's own entry.** An album has its credits from one entry, but others can stand beside it: a Discogs release without a master, which adds studio names, or an entry whose address opens the album. The monthly list leaves those out. They were all read once, in December 2026, and a link went only if readers of two vendors called it another record. It stayed if one release of the entry is the album in some edition, such as one volume that MusicBrainz files under the set, since its address opens the right album then. And an address moved only to an album that is read as the same record.

**A refusal does not always mean another record.** `refused_but_same.tsv` has the pairs that most readers call the same record and that stay refused all the same, each with the reason: the album has another entry, the link would take an address or a link from another album, or the album is only a part or one edition of the entry. It names the two releases that fit best, which are not always the ones in `verdicts.tsv`. Do not take a refusal of these as a sign of a different record.
