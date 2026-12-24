#!/usr/bin/env python3
"""Turn readers' answers into verdicts.

  merge_answers.py READ_DIR... --verdicts verdicts.tsv --disagree OUT.tsv --doubtful OUT.tsv

--verdicts is the file that `code-links` wrote beside the list. Each READ_DIR holds cards/key.tsv, from make_cards.py, and one folder of answer files per
reader, called vendor-model: claude-opus/001.tsv, gpt-astra/001.tsv. A folder is one vote. Those who voted for the verdict go in `read_by`; for a refusal,
that is everyone who said it is another record.

What agrees with the compiler's rule needs one reader. What overturns it (`same` for a link the rule refuses, anything else for one it keeps) and `unclear`
need two who agree, or two of three. What was read as `same` goes only if two agree that it is another record. What is not settled, or not answered, goes
to --disagree, in the format make_cards.py reads, and keeps the verdict it has. A verdict replaces an earlier one on the same two releases, and `same`
overrules what else was read on that album and entry. Nothing is written unless every file can be read in full.

`same` on a single release (`dr:`) is written as `edition` if the list calls it a "new edition", or if the album has one already. That takes readers from two
vendors, since it refuses the rest of the release's master.

A link by URL (`shares` is `url`) goes only if readers from two vendors say it is another record, and one of two things is known, from this pass or before: a
better entry, which was read as the album and which the row then names in `better`, or the album that the entry really is. Without either the link stays, and
is listed in --doubtful for a person to look at.
"""
import argparse, csv, glob, os, re
from collections import Counter, defaultdict

ANSWERS = ("same", "holds", "part", "related", "different", "unclear")
NO = ("holds", "part", "related", "different")
YES = ("same", "edition")
COLUMNS = ("rg_gid", "entry", "verdict", "read_by", "mb_release", "dc_release", "mb_print", "dc_print", "better")
LINK = ("rg_gid", "entry", "mb_release", "dc_release", "mb_print", "dc_print", "shares", "why")


def rows(path, columns):
    """The rows of a TSV, or an error if a line is not whole."""
    with open(path, newline="") as f:
        head, *lines = csv.reader(f, delimiter="\t", quoting=csv.QUOTE_NONE)
    if tuple(head) != columns:
        raise SystemExit(f"{path}: unexpected header")
    for n, line in enumerate(lines, 2):
        if len(line) != len(columns):
            raise SystemExit(f"{path}:{n}: expected {len(columns)} columns")
    return [dict(zip(columns, line)) for line in lines]


def pair_of(row):
    return row["mb_release"], row["dc_release"]


def place_of(row):
    return row["rg_gid"], row["entry"]


def prints_of(row):
    """The fingerprints, without the `?` that they have in the file until what has changed is read again."""
    return row["mb_print"].lstrip("?"), row["dc_print"].lstrip("?")


def settle(votes, why, was_right):
    """The verdict of {reader: answer}, or None if it needs another reader. `was_right`: read as `same`, or made by URL."""
    count = Counter(votes.values())
    top, n = count.most_common(1)[0]
    if len(votes) == 1:
        rule_keeps = was_right or why not in ("last link", "refused, a name agrees")
        return top if top != "unclear" and (top == "same") == rule_keeps else None
    if n * 2 > len(votes) and not (top == "unclear" and was_right):
        return top
    others = [(c, a) for a, c in count.items() if a not in ("same", "unclear")]
    if sum(c for c, _ in others) * 2 > len(votes):
        most = [a for c, a in others if c == max(others)[0]]
        return most[0] if len(most) == 1 else "related"  # another record, but they differ on how
    return "unclear" if count["unclear"] and len(votes) > 2 and not was_right else None


def read_answers(dirs):
    """The links on the cards, by their two releases, and each one's {reader: answer}."""
    links, votes = {}, defaultdict(dict)
    for d in dirs:
        key = {}
        for link in rows(os.path.join(d, "cards", "key.tsv"), ("answer", *LINK)):
            card = link.pop("answer")
            if key.setdefault(card, link) is not link or links.setdefault(pair_of(link), link) != link:
                raise SystemExit(f"{d}: {card} is on two cards, or was read before something changed")
        for path in sorted(glob.glob(os.path.join(d, "*", "*.tsv"))):
            reader = os.path.basename(os.path.dirname(path))
            if reader == "cards":
                continue
            if not re.fullmatch(r"[a-z0-9]+-[a-z0-9.-]+", reader):
                raise SystemExit(f"{path}: call the folder vendor-model, such as claude-opus")
            with open(path) as f:
                lines = f.read().splitlines()
            for n, line in enumerate(lines, 1):
                card, answer = (line.split("\t") + [""])[:2]
                if card not in key or answer.strip() not in ANSWERS:
                    raise SystemExit(f"{path}:{n}: not an answer: {line.strip()[:80]!r}")
                if votes[pair_of(key[card])].setdefault(reader, answer.strip()) != answer.strip():
                    raise SystemExit(f"{path}:{n}: {reader} has two answers on {card}")
    return links, votes


def read_verdicts(path):
    out = {}
    for r in rows(path, COLUMNS) if os.path.exists(path) else []:
        if out.setdefault(pair_of(r), r) is not r or r["verdict"] not in (*ANSWERS, "edition"):
            raise SystemExit(f"{path}: a second or unknown verdict on {pair_of(r)}")
    return out


def write(path, columns, lines):
    with open(path + ".part", "w") as f:
        f.write("\t".join(columns) + "\n")
        f.writelines("\t".join(r[c] for c in columns) + "\n" for r in lines)
    os.replace(path + ".part", path)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("read_dirs", nargs="+")
    ap.add_argument("--verdicts", required=True)
    ap.add_argument("--disagree", required=True)
    ap.add_argument("--doubtful", required=True)
    a = ap.parse_args()
    if len({os.path.realpath(p) for p in (a.verdicts, a.disagree, a.doubtful)}) < 3:
        raise SystemExit("--verdicts, --disagree and --doubtful must be three files")
    links, votes = read_answers(a.read_dirs)
    verdicts = read_verdicts(a.verdicts)
    has_same = lambda rows: {place_of(r) for r in rows if r["verdict"] in YES}
    known = has_same(verdicts.values())
    has_edition = {r["rg_gid"] for r in verdicts.values() if r["verdict"] == "edition"}
    todo, doubtful, settled = [], [], {}
    for k, link in links.items():
        now = verdicts.get(k, link)
        if (place_of(now), prints_of(now)) != (place_of(link), prints_of(link)):
            raise SystemExit(f"{place_of(link)} has changed since these cards were made: list again")
        was_right = place_of(link) in known or link["shares"] == "url"
        verdict = settle(votes[k], link["why"], was_right) if votes[k] else None
        backers = sorted(r for r, v in votes[k].items() if v == verdict or v in NO and verdict in NO)
        if verdict == "same" and link["entry"].startswith("dr:") and (link["why"] == "new edition" or link["rg_gid"] in has_edition):
            verdict = "edition"
        needs_two = verdict == "edition" or link["shares"] == "url" and verdict in NO
        if verdict is None or needs_two and len({r.split("-")[0] for r in backers}) < 2:
            todo.append(link)
        else:
            settled[k] = dict(link, verdict=verdict, read_by="+".join(backers), better="")
    fits = has_same({**verdicts, **settled}.values())
    # A "same" that has to be read again, or cannot be placed, says nothing about other links.
    sure = sorted(has_same(r for r in {**verdicts, **settled}.values() if r["mb_print"][:1] not in ("", "?")))
    has_its_album = {entry for _, entry in sure}
    has_its_entry = dict(sure)
    album = defaultdict(list)
    for k, link in links.items():
        album[link["rg_gid"]].append(k)
    for k, row in settled.items():
        if row["verdict"] in NO and place_of(row) not in fits:
            others = [x for x in album[row["rg_gid"]] if links[x]["entry"] != row["entry"]]
            row["better"] = has_its_entry.get(row["rg_gid"], "")
            if row["shares"] == "url" and not row["better"] and row["entry"] not in has_its_album:
                (doubtful if all(x in settled for x in others) else todo).append(row)
    # What needs another reader keeps the verdict it had.
    for row in [*doubtful, *todo]:
        settled.pop(pair_of(row), None)
    # Where a link stays, what else was read there has no say any more.
    stays = has_same(settled.values()) | {place_of(r) for r in doubtful}
    verdicts = {k: r for k, r in {**verdicts, **settled}.items() if r["verdict"] in YES or place_of(r) not in stays}
    # A doubtful link is not asked about again until something changes.
    verdicts.update((pair_of(r), dict(r, verdict="unclear")) for r in doubtful)
    write(a.verdicts, COLUMNS, sorted(verdicts.values(), key=lambda r: (r["rg_gid"], r["entry"], r["mb_release"], int(r["dc_release"]))))
    write(a.disagree, LINK, todo)
    write(a.doubtful, COLUMNS, doubtful)
    tally = Counter(r["verdict"] for r in settled.values())
    print(dict(tally), f"{len(todo)} to read once more, {len(doubtful)} doubtful links by URL kept, {len(verdicts)} verdicts in all")


if __name__ == "__main__":
    main()
