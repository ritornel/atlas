# How many Discogs links are wrong

`measure.py` draws a sample of the links in a finished build, has models read them, and works out the share of wrong ones with its range. It shows whether a change to the links helps or harms. It says nothing about right links that are missing.

**Last measured: December 2026.** 0.33% of 2,607,847 links are wrong, or 1 in 302, with a 95% range of 1 in 204 to 1 in 373. 88 of 8,000 cards were. Most of them are a set or a mixed entry that has the album, or one part of it: only 20 of the 88 are another record altogether, going by what most of their readers said. The rubric was the one from before 23 December, by which an even mix still passed.

| Risk group | Links | Cards | Wrong | 95% range |
|---|---|---|---|---|
| 1 beside an own entry, fits less than 0.9 | 7,215 | 150 | 23 | 9.98% to 22.11% |
| 2 main release another record, some edition fits better | 39,398 | 550 | 18 | 1.95% to 5.12% |
| 3 no edition fits by titles, nor by lengths | 69,278 | 650 | 18 | 1.65% to 4.34% |
| 4 main release fits in part, another edition fully | 34,187 | 250 | 4 | 0.44% to 4.05% |
| 5 no edition fits by titles, but the lengths do | 65,387 | 300 | 3 | 0.21% to 2.89% |
| 6 fits in part | 103,559 | 500 | 4 | 0.22% to 2.04% |
| 7 fits mostly | 296,796 | 1,150 | 0 | 0.00% to 0.32% |
| 8 fits | 1,368,781 | 2,500 | 0 | 0.00% to 0.15% |
| 8b beside an own entry, fits | 13,342 | 150 | 15 | 5.71% to 15.96% |
| 9 worked out by the compiler | 336,120 | 800 | 0 | 0.00% to 0.46% |
| E one release of an entry | 3,283 | 150 | 0 | 0.00% to 2.43% |
| S linked by the steps that need no reader | 270,501 | 850 | 3 | 0.07% to 1.03% |

## The rules

Settle these before the draw, and change nothing after it.

- **What is measured.** Every tie between an album and a Discogs entry in the build, one row each. Either the album has its credits or a studio from the entry, or the entry's address opens the album. A tie to one release of an entry has that release as its entry.
- **What is wrong.** A link that is not `same` by the [rubric](../code-links/RUBRIC.md), also one that is only unclear.
- **The draw.** Links whose tracks do not fit are wrong far more often, so each risk group has cards of its own (`cards.tsv`) and counts in the end by its size in the build. Within a group the links with the lowest SHA-256 of the list's hash, the album and the entry are drawn. Albums without a release in MusicBrainz are left out and counted, since they have no tracks to show.
- **The reading.** One reader reads every card once. What it does not call `same`, and the first 300 that it does, are read twice more: by a new session of the same model and by a model of another vendor. Neither is told which are which. A link is right if two of its three readings say `same`.
- **When it does not count.** 200 known cases are hidden among the cards, 100 wrong pairs and 100 right ones. If the first reader accepts more than 3 of the wrong ones or refuses more than 3 of the right ones, there is no rate.
- **The range.** The exact 95% intervals of the groups, weighted by size and put together by the MOVER method, which makes it a little too wide rather than too narrow.

## How to run it

The build has to have been made with `--link-log` (or `ATLAS_LINK_LOG`). The steps write to a folder outside the repository, here `/tmp/measure`. `measure.py` runs with [uv](https://docs.astral.sh/uv/), which brings DuckDB.

1. **Copy the tables** that are needed from [the mirror](../../docs/BUILDING.md#the-mirror), and list the links of the build.

   ```bash
   curation/measure/measure.py tables /tmp/measure/tables
   cargo run --release --bin atlas-reader -- links /path/to/atlas --out-dir /tmp/measure
   curation/measure/measure.py links --tables /tmp/measure/tables \
     --album-links /tmp/measure/album_links.tsv --redirects /tmp/measure/redirects.tsv \
     --link-log /path/to/links.tsv --verdicts curation/code-links/verdicts.tsv \
     --new-links /path/to/atlas/v1/2026-12/new_links.tsv --out /tmp/measure/links.parquet
   ```

2. **Sort them by risk and draw.** `known.tsv` has the 200 known cases: `rg_gid`, `entry`, `mb_release`, `dc_release` and `kind`, which begins with `known right` or `known wrong`. A case that is drawn as well has to be replaced. Take right links that people made and wrong pairs that look right, and only what two readers agree on by today's rubric. It is not kept here, so that no reader has seen it.

   ```bash
   curation/measure/measure.py risk /tmp/measure/links.parquet /tmp/measure/tables --out /tmp/measure/risk.parquet
   curation/measure/measure.py draw /tmp/measure/risk.parquet /tmp/measure/tables \
     --cards curation/measure/cards.tsv --known known.tsv --verdicts curation/code-links/verdicts.tsv --out /tmp/measure/draw
   curation/code-links/make_cards.py /tmp/measure/draw/deck.tsv /tmp/measure/read1/cards
   ```

3. **Have the cards read,** as in [the monthly reading](../code-links/README.md). A reader gets the rubric and its cards, and never sees `cards/key.tsv` or `draw/secret/`. The answers go beside the cards, in `read1/<vendor>-<model>/`.

4. **Count,** make cards from `deck2.tsv` for the two other readers, with whole track lists, and count again.

   ```bash
   curation/measure/measure.py count /tmp/measure/draw --first /tmp/measure/read1/gpt-astra
   curation/code-links/make_cards.py /tmp/measure/draw/deck2.tsv /tmp/measure/read2/cards --whole
   curation/measure/measure.py count /tmp/measure/draw --first /tmp/measure/read1/gpt-astra \
     --second /tmp/measure/read2/gpt-astra --second /tmp/measure/read2/claude-fable
   ```

   Wait until every reader is done before the last count. One that is still running can change its answers.
