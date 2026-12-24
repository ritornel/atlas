# Working on Ritornel Atlas

This repository compiles public music metadata into a static archive, the atlas, and verifies it. `README.md` says what each folder is, and `docs/BUILDING.md` how a build runs.

## Commands

`mise.toml` pins the tools and `rust-toolchain.toml` the Rust version. A new checkout needs `mise trust` and `mise install` once.

- `mise run check` runs everything CI does: formatting, clippy with warnings denied, the Rust and Python tests, licences and shellcheck.
- `mise run advisories` checks the dependencies for known vulnerabilities. CI does that every day and not on pull requests.
- `cargo test -p atlas-credits` and so on for one crate. `atlas-compiler`'s tests take the longest, under a minute.

## Rules

- **`atlas-format` stays small.** Programs that read atlases depend on it. It and `atlas-credits` have no network, file, database or command-line dependency, and no unsafe code.
- **Untrusted input never panics.** `unwrap`, `expect`, `panic!` and unchecked arithmetic on lengths are out of the crates, tests aside. Check a proof or a hash before decompressing, and every bound before allocating.
- **The format is fixed.** A change to `docs/schema.md`, `docs/trust-and-envelope.md`, a record, a limit or a hash input needs a reason in the pull request, and a look at whether an old reader fails closed.
- **The same inputs give the same bytes.** Sort whatever comes out of a hash map.
- **`docs/HUB-SPEC.md` and `crates/atlas-credits` say the same.** Code cites its sections by number, so the numbers do not move. A change goes into both and into `conformance/`.
- **Link rules are measured, not guessed.** The steps in `link_steps.rs` and the keys in `link_keys.rs` are frozen as they were judged (`curation/missing-links/README.md`). A change to which links are made needs new cards read.
- **`curation/code-links/verdicts.tsv` changes only through a reading,** by the steps in `curation/code-links/README.md`.
- **Fixtures are invented.** No test, example or document has anything from somebody's own library or listening history. Tests use names such as "Harbour Songs" and "Example Band". The IDs of MusicBrainz's and Discogs's placeholder artists are the only real ones.
- **Layer 1 is CC0.** The compiler reads no table of MusicBrainz's derived dump, which is under CC BY-NC-SA. A test looks for their names.
- **The mirror is only read,** one query at a time.
- **No keys.** Nothing here holds or reads a signing key, a token or a password. The database is found through the environment.

## Pull requests

- Changes go through a pull request to `main`, and are squashed.
- **Public repository.** Write everything, commits and pull requests included, for a reader who has only this repository. Do not mention private notes, machines or paths.
- **Public GitHub issues.** Follow the organization's issue standard in [`ritornel/ritornel`'s `ritornel-issues` skill](https://github.com/ritornel/ritornel/blob/main/.agents/skills/ritornel-issues/SKILL.md).
- **AI attribution.** Never add `Co-Authored-By:` trailers for AI models or agents to commits or squash merges (reserve them for human co-authors). End the pull request description with one closing line naming the authoring model(s) and harness(es), for example `Written with Claude Opus 5.6 (Claude Code), reviewed by GPT-6.3 Astra (Codex).` When another model updates the pull request, rewrite that line instead of appending to it.
