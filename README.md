# Ritornel Atlas

A compiler, format and verifier for a static copy of public music metadata: albums, people, credits and IDs from MusicBrainz and Discogs, with Wikidata, Muziekweb and AcousticBrainz beside them.

An atlas is a folder of small compressed files, some 10 GB for everything. A program finds an album in it by disc ID, barcode, track lengths or title, and reads the few files that have its record, checking each against the atlas's manifest. It needs no server and no database. [Ritornel](https://github.com/ritornel/ritornel), a music player for a collection you own, is what it is made for.

**Where it is.** An atlas can be built and read as a local folder. Nothing is published yet, the signing and serving over HTTPS that the format describes are not in use, and Ritornel does not read atlases yet.

## What is here

| | |
|---|---|
| [`crates/atlas-format`](crates/atlas-format) | The format: namespaces, records, limits, shards and their proofs, the manifest, signed documents. It does no network or file access and is what a program that reads atlases needs |
| [`crates/atlas-credits`](crates/atlas-credits) | Builds an album's credits from the source tables, and checks them |
| [`crates/atlas-compiler`](crates/atlas-compiler) | Builds a whole atlas from the dumps of a month |
| [`crates/atlas-reader`](crates/atlas-reader) | Opens a local atlas: verifies it, shows a record, compares two builds, measures how well albums are found |
| [`curation`](curation) | What readers decided about links between MusicBrainz and Discogs, and the tools for reading and measuring them |
| [`conformance`](conformance) | Invented fixtures for the credits specification |
| [`docs`](docs) | The specifications and the runbook |

- [Building and checking an atlas](docs/BUILDING.md)
- [Namespaces and records](docs/schema.md)
- [Trust chain and wire envelope](docs/trust-and-envelope.md)
- [Credits: what a catalogue builds and a hub does](docs/HUB-SPEC.md)

## Development

Rust is pinned in `rust-toolchain.toml`, and the other tools in [`mise.toml`](mise.toml). `mise run check` runs what CI runs:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The tests need `python3` and no database. A full build needs [its inputs](docs/BUILDING.md#what-goes-in).

## Licences

Everything in this repository is under the [MIT License](LICENSE), the TSV files in `curation` included. Those have IDs of MusicBrainz and Discogs, what readers answered, fingerprints of titles, the names of the models that read, and the sizes of a sample.

An atlas has the licences of the data in it, by layer:

- **Layer 1** is meant to be CC0 1.0, and **is not yet**: the genres and first-release years that come from MusicBrainz's derived dump are under CC BY-NC-SA 3.0 ([details](docs/schema.md#61-layer-1-cc0-10-and-portraits)). Do not pass on an atlas as CC0 while it has them.
- **Layer 2** has AcousticBrainz, which is CC0 1.0, and Muziekweb, which is [ODC-By 1.0](https://opendatacommons.org/licenses/by/1-0/) and has to be named wherever its data is shown.

This project is not affiliated with MusicBrainz, Discogs, Wikidata or Muziekweb.
