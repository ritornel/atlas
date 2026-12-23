#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.12"
# dependencies = ["duckdb==2.0.1"]
# ///
"""Measure how many of a build's Discogs links are wrong. README.md has the procedure.

  measure.py tables TABLES_DIR                      copy what is needed from the mirror
  measure.py links ...  --out links.parquet         one row for each album and entry the build ties together
  measure.py risk links.parquet TABLES_DIR --out risk.parquet
                                                    sort them by how well the tracks fit
  measure.py draw risk.parquet TABLES_DIR ...       draw the cards
  measure.py count DIR ...                          count the answers
"""
import argparse, csv, glob, hashlib, heapq, math, os, random
from collections import Counter, defaultdict

ANSWERS = ("same", "holds", "part", "related", "different", "unclear")
# The columns that make_cards.py reads. Fingerprints are only for verdicts, so a card for measuring has none.
LINK = ("rg_gid", "entry", "mb_release", "dc_release", "mb_print", "dc_print", "shares", "why")
KIND = ("rg_gid", "entry", "kind", "group", "order")
KNOWN = ("rg_gid", "entry", "mb_release", "dc_release", "kind")
KNOWN_KINDS = ("known right", "known wrong")
KNOWN_EACH = 100  # how many known cases of each kind are hidden among the cards
MAX_MISTAKES = 3  # how many of each the first reader may get wrong
READ_AGAIN = 300  # links that the first reader accepts and that are read twice more

TABLES = {
    "mb_release_group": "SELECT id, gid, type FROM mirror.mb.release_group",
    "mb_release": "SELECT id, gid, release_group FROM mirror.mb.release",
    "mb_medium": "SELECT id, release, position FROM mirror.mb.medium",
    "mb_track": "SELECT medium, position, name, length, is_data_track FROM mirror.mb.track",
    "xw_release": "SELECT mb_release_id, discogs_release_id, by_url, by_barcode, in_dump FROM mirror.crosswalk.release_mb_discogs",
    "dc_master": "SELECT id, main_release_id FROM mirror.discogs.master",
    "dc_release": "SELECT id, master_id FROM mirror.discogs.release",
    "dc_release_track": "SELECT release_id, seq, position, title, duration_s FROM mirror.discogs.release_track",
}

# The first that holds. The tracks of an album are compared with every release of the entry by title:
# `main` is how well the entry's main release fits, `best` the release that fits best, and `lengths` how
# many track lengths agree where the titles do not. 1 is a full fit.
RISK = """CASE
 WHEN made_by = 'edition' THEN 'E one release of an entry'
 WHEN made_by = 'step' THEN 'S linked by the steps that need no reader'
 WHEN made_by = 'derived' THEN '9 worked out by the compiler'
 WHEN use <> 'credits' AND coalesce(greatest(best, lengths), 0) < 0.9 THEN '1 beside an own entry, fits less than 0.9'
 WHEN use <> 'credits' THEN '8b beside an own entry, fits'
 WHEN main < 1/3 AND best >= 1/3 THEN '2 main release another record, some edition fits better'
 WHEN coalesce(main, 0) < 1/3 AND coalesce(lengths, 0) < 0.8 THEN '3 no edition fits by titles, nor by lengths'
 WHEN main < 2/3 AND best >= 0.9 THEN '4 main release fits in part, another edition fully'
 WHEN coalesce(main, 0) < 1/3 THEN '5 no edition fits by titles, but the lengths do'
 WHEN main < 2/3 THEN '6 fits in part'
 WHEN main < 0.9 THEN '7 fits mostly'
 ELSE '8 fits' END"""


def connect(tables=None, threads=4, memory="9GB"):
    import duckdb  # counting needs none
    c = duckdb.connect()
    c.execute(f"SET threads = {threads}; SET memory_limit = '{memory}'; SET preserve_insertion_order = false")
    for name in TABLES if tables else ():
        c.execute(f"CREATE VIEW {name} AS FROM '{os.path.join(tables, name)}.parquet'")
    return c


def tsv(path, names=None):
    """A TSV as DuckDB reads it: every column text, no quoting."""
    head = f"header = false, names = {list(names)}" if names else "header = true"
    return f"read_csv('{path}', delim = '\t', quote = '', escape = '', all_varchar = true, {head})"


def rows(path, columns):
    with open(path, newline="") as f:
        reader = csv.DictReader(f, delimiter="\t", quoting=csv.QUOTE_NONE)
        if tuple(reader.fieldnames) != tuple(columns):
            raise SystemExit(f"{path}: expected the columns {', '.join(columns)}")
        return list(reader)


def place(row):
    return row["rg_gid"], row["entry"]


def known_kind(kind):
    """Which kind of known case this is, or None for a link that was drawn. More words may follow, such as `known wrong, set or part`."""
    return next((k for k in KNOWN_KINDS if kind.startswith(k)), None)


def write(path, columns, lines):
    with open(path, "w") as f:
        f.write("\t".join(columns) + "\n")
        f.writelines("\t".join(str(r[c]) for c in columns) + "\n" for r in lines)


def sha256(path):
    with open(path, "rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


# --- tables ---


def export_tables(a):
    """The mirror is found by the libpq variables (PGHOST and so on) and only read."""
    c = connect()
    c.execute("INSTALL postgres; LOAD postgres; SET pg_connection_limit = 3; ATTACH '' AS mirror (TYPE postgres, READ_ONLY)")
    os.makedirs(a.tables, exist_ok=True)
    for name, query in TABLES.items():
        path = os.path.join(a.tables, name + ".parquet")
        if not os.path.exists(path):
            c.execute(f"COPY ({query}) TO '{path}.part' (FORMAT parquet, COMPRESSION zstd)")
            os.replace(path + ".part", path)
        print(name, c.execute(f"SELECT count(*) FROM '{path}'").fetchone()[0], flush=True)


# --- links ---


def list_links(a):
    c = connect(a.tables)
    c.execute(f"CREATE TABLE album AS SELECT album, nullif(master, '') master, nullif(derived, '') derived FROM {tsv(a.album_links)}")
    c.execute(f"CREATE TABLE redirect AS SELECT entry, album FROM {tsv(a.redirects)}")
    c.execute(f"""CREATE TABLE used AS SELECT DISTINCT album, CASE WHEN used = 'r' THEN 'dr:' ELSE 'dm:' END || id entry
        FROM {tsv(a.link_log, ('album', 'used', 'id'))} WHERE used IN ('m', 'e', 'r')""")
    c.execute(f"CREATE TABLE edition AS SELECT DISTINCT 'm:' || rg_gid album, entry FROM {tsv(a.verdicts)} WHERE verdict = 'edition'")
    c.execute(f"CREATE TABLE step AS SELECT DISTINCT 'm:' || rg_gid album, entry FROM {tsv(a.new_links)}")
    # What gave an album something, and what only opens it. The address of a release stands for its master, unless the album is that one release.
    c.execute("""CREATE TABLE tied AS
        SELECT album, entry, true gives FROM used
        UNION ALL SELECT album, 'dm:' || master, true FROM album WHERE master IS NOT NULL
        UNION ALL SELECT album, derived, true FROM album WHERE derived IS NOT NULL
        UNION ALL SELECT r.album, CASE WHEN d.master_id > 0 AND e.album IS NULL THEN 'dm:' || d.master_id ELSE r.entry END, false
        FROM redirect r LEFT JOIN edition e USING (album, entry)
        LEFT JOIN dc_release d ON r.entry[:3] = 'dr:' AND d.id = try_cast(r.entry[4:] AS int)""")
    c.execute(f"""COPY (
        SELECT t.album[3:] rg_gid, t.entry,
            CASE WHEN s.album IS NOT NULL THEN 'step' WHEN a.derived = t.entry THEN 'derived'
                 WHEN e.album IS NOT NULL THEN 'edition' ELSE 'crosswalk' END made_by,
            CASE WHEN gives AND (a.master IS NULL OR t.entry = 'dm:' || a.master) THEN 'credits'
                 WHEN gives THEN 'studios' ELSE 'address' END use
        FROM (SELECT album, entry, bool_or(gives) gives FROM tied GROUP BY ALL) t
        LEFT JOIN step s USING (album, entry) LEFT JOIN edition e USING (album, entry) LEFT JOIN album a USING (album)
        ORDER BY 1, 2) TO '{a.out}' (FORMAT parquet)""")
    for r in c.execute(f"SELECT use, made_by, count(*) FROM '{a.out}' GROUP BY ALL ORDER BY 1, 3 DESC").fetchall():
        print(*r, sep="\t")


# --- risk ---


def sort_by_risk(a):
    c = connect(a.tables, a.threads)
    c.execute(r"CREATE MACRO key(s) AS regexp_replace(lower(strip_accents(coalesce(s, ''))), '[^\p{L}\p{N}]', '', 'g')")
    c.execute(f"CREATE TABLE link AS SELECT rg_gid, entry FROM '{a.links}'")
    c.execute("CREATE TABLE fit (rg_gid varchar, entry varchar, best double, main double)")
    c.execute("CREATE TABLE timed (rg_gid varchar, entry varchar, lengths double)")
    for part in range(a.parts):
        compare_titles(c, f"hash(rg_gid || 'risk') % {a.parts} = {part}")
        print(f"titles {part + 1} of {a.parts}", flush=True)
    for part in range(a.parts):
        compare_lengths(c, f"hash(rg_gid || 'lengths') % {a.parts} = {part}")
        print(f"lengths {part + 1} of {a.parts}", flush=True)
    c.execute(f"""COPY (SELECT rg_gid, entry, made_by, use, {RISK} risk FROM '{a.links}'
        LEFT JOIN fit USING (rg_gid, entry) LEFT JOIN timed USING (rg_gid, entry) ORDER BY 1, 2) TO '{a.out}' (FORMAT parquet)""")
    for r in c.execute(f"SELECT risk, count(*) FROM '{a.out}' GROUP BY 1 ORDER BY 1").fetchall():
        print(*r, sep="\t")


def pick(c, source):
    """The links of `source` with every release of both sides."""
    c.execute(f"CREATE OR REPLACE TEMP TABLE picked AS {source}")
    c.execute("""CREATE OR REPLACE TEMP TABLE mb AS SELECT DISTINCT p.rg_gid, r.id release
        FROM picked p JOIN mb_release_group g ON g.gid = p.rg_gid::uuid JOIN mb_release r ON r.release_group = g.id""")
    c.execute("""CREATE OR REPLACE TEMP TABLE dc AS
        SELECT p.rg_gid, p.entry, d.id release, coalesce(m.main_release_id = d.id, false) is_main FROM picked p
        JOIN dc_release d ON d.master_id = p.entry[4:]::int LEFT JOIN dc_master m ON m.id = d.master_id WHERE p.entry[:3] = 'dm:'
        UNION ALL SELECT rg_gid, entry, entry[4:]::int, true FROM picked WHERE entry[:3] = 'dr:'""")


def compare_titles(c, where):
    """The share of titles that both have, among all that either has, for the best pair of releases."""
    pick(c, f"SELECT rg_gid, entry FROM link WHERE {where}")
    c.execute("""CREATE OR REPLACE TEMP TABLE mb_titles AS SELECT r.release, list(DISTINCT key(t.name)) FILTER (key(t.name) <> '') titles
        FROM (SELECT DISTINCT release FROM mb) r JOIN mb_medium m ON m.release = r.release JOIN mb_track t ON t.medium = m.id
        WHERE NOT t.is_data_track GROUP BY 1""")
    c.execute("""CREATE OR REPLACE TEMP TABLE dc_titles AS SELECT r.release, list(DISTINCT key(t.title)) FILTER (key(t.title) <> '') titles
        FROM (SELECT DISTINCT release FROM dc) r JOIN dc_release_track t ON t.release_id = r.release
        WHERE trim(coalesce(t.position, '')) <> '' GROUP BY 1""")
    c.execute("""INSERT INTO fit SELECT rg_gid, entry, max(share), max(share) FILTER (is_main) FROM (
        SELECT dc.rg_gid, dc.entry, dc.is_main, coalesce(len(list_intersect(a.titles, b.titles))
            / nullif(len(list_distinct(list_concat(a.titles, b.titles))), 0), 0) share
        FROM dc JOIN dc_titles b USING (release) JOIN mb USING (rg_gid) JOIN mb_titles a ON a.release = mb.release) GROUP BY ALL""")


def compare_lengths(c, where):
    """Where no release fits by two thirds of its titles: the share of tracks within 3 seconds, in order, for the best pair of like size."""
    pick(c, f"SELECT rg_gid, entry FROM link LEFT JOIN fit USING (rg_gid, entry) WHERE (best < 2/3 OR best IS NULL) AND {where}")
    c.execute("""CREATE OR REPLACE TEMP TABLE a AS SELECT mb.rg_gid, mb.release,
            row_number() OVER (PARTITION BY mb.rg_gid, mb.release ORDER BY m.position, t.position) i, t.length / 1000 s
        FROM mb JOIN mb_medium m ON m.release = mb.release JOIN mb_track t ON t.medium = m.id WHERE NOT t.is_data_track""")
    c.execute("""CREATE OR REPLACE TEMP TABLE b AS SELECT dc.rg_gid, dc.entry, dc.release,
            row_number() OVER (PARTITION BY dc.rg_gid, dc.entry, dc.release ORDER BY t.seq) i, t.duration_s s
        FROM dc JOIN dc_release_track t ON t.release_id = dc.release WHERE trim(coalesce(t.position, '')) <> ''""")
    c.execute("""CREATE OR REPLACE TEMP TABLE pair AS
        WITH an AS (SELECT rg_gid, release, max(i) n, count(*) FILTER (s > 0) timed FROM a GROUP BY ALL),
             bn AS (SELECT rg_gid, entry, release, max(i) n, count(*) FILTER (s > 0) timed FROM b GROUP BY ALL)
        SELECT rg_gid, entry, an.release mb_release, bn.release dc_release, greatest(an.n, bn.n) n FROM an JOIN bn USING (rg_gid)
        WHERE abs(an.n - bn.n) <= greatest(1, an.n // 10) AND an.timed * 2 > an.n AND bn.timed * 2 > bn.n
        QUALIFY row_number() OVER (PARTITION BY rg_gid, entry ORDER BY abs(an.n - bn.n), an.release, bn.release) <= 30""")
    c.execute("""INSERT INTO timed SELECT rg_gid, entry, max(share) FROM (
        SELECT p.rg_gid, p.entry, count(*) FILTER (abs(a.s - b.s) <= 3) / any_value(p.n) share FROM pair p
        JOIN a ON a.rg_gid = p.rg_gid AND a.release = p.mb_release
        JOIN b ON b.rg_gid = p.rg_gid AND b.entry = p.entry AND b.release = p.dc_release AND b.i = a.i
        GROUP BY p.rg_gid, p.entry, p.mb_release, p.dc_release) GROUP BY ALL""")


# --- draw ---


def draw(a):
    """In each risk group, the links with the lowest SHA-256 of the file's hash, the album and the entry."""
    c = connect(a.tables)
    wanted = {r["group"]: int(r["cards"]) for r in rows(a.cards, ("group", "cards"))}
    seed = sha256(a.risk)
    print("SHA-256 of the links", seed)
    bare = {g for g, in c.execute("SELECT g.gid::varchar FROM mb_release_group g ANTI JOIN mb_release r ON r.release_group = g.id").fetchall()}
    size, left_out, lowest = Counter(), 0, defaultdict(list)
    for album, entry, made_by, use, group in c.execute(f"SELECT rg_gid, entry, made_by, use, risk FROM '{a.risk}'").fetchall():
        if album in bare:  # no tracks to show
            left_out += 1
            continue
        size[group] += 1
        order = int(hashlib.sha256((seed + album + entry).encode()).hexdigest(), 16)
        item = (-order, album, entry, f"{made_by}/{use}", group)
        if len(lowest[group]) < wanted.get(group, 0):
            heapq.heappush(lowest[group], item)
        elif lowest[group] and item > lowest[group][0]:
            heapq.heapreplace(lowest[group], item)
    if set(size) != set(wanted) or any(len(lowest[g]) != n for g, n in wanted.items()):
        raise SystemExit(f"{a.cards} does not fit the groups: {dict(size)}")
    print(left_out, "links left out, of albums without a release")
    drawn = sorted((x for group in lowest.values() for x in group), reverse=True)
    known = rows(a.known, KNOWN)
    kinds = Counter(known_kind(r["kind"]) for r in known)
    if len(set(map(place, known))) != len(known) or kinds != dict.fromkeys(KNOWN_KINDS, KNOWN_EACH):
        raise SystemExit(f"{a.known} needs {KNOWN_EACH} different cases of each kind, and has {dict(kinds)}")
    if both := set(map(place, known)) & {x[1:3] for x in drawn}:
        raise SystemExit(f"put others in {a.known} for these, which were drawn: {sorted(both)}")
    pairs = releases_to_show(c, [x[1:3] for x in drawn], a.verdicts)
    deck = [dict(rg_gid=album, entry=entry, mb_release=mb, dc_release=dc, kind=kind, group=group, order=f"{-order:064x}")
            for (order, album, entry, kind, group), (mb, dc) in zip(drawn, pairs)]
    deck += [dict(r, group="", order="") for r in known]
    random.Random(seed).shuffle(deck)
    os.makedirs(os.path.join(a.out, "secret"))
    write(os.path.join(a.out, "sizes.tsv"), ("group", "links", "cards"), [dict(group=g, links=size[g], cards=wanted[g]) for g in sorted(wanted)])
    write(os.path.join(a.out, "deck.tsv"), LINK, [dict(r, mb_print="", dc_print="", shares="", why="read") for r in deck])
    write(os.path.join(a.out, "secret", "kinds.tsv"), KIND, deck)
    print(len(deck), "cards. Readers never see", os.path.join(a.out, "secret"))


def releases_to_show(c, links, verdicts):
    """The two releases of each card: the first pair of the crosswalk, or else the pair that a reader linked the two by, or else the first release
    of the album and the entry's main one."""
    c.execute("CREATE TEMP TABLE card (i int, rg_gid varchar, entry varchar, master int, release int)")
    c.executemany("INSERT INTO card VALUES (?, ?, ?, ?, ?)", [
        (i, album, entry, *((int(entry[3:]), None) if entry[:3] == "dm:" else (None, int(entry[3:])))) for i, (album, entry) in enumerate(links)])
    return [pair for _, *pair in c.execute(f"""
        WITH mb AS (SELECT i, r.id, r.gid::varchar gid FROM card JOIN mb_release_group g ON g.gid = rg_gid::uuid JOIN mb_release r ON r.release_group = g.id),
        crossed AS (SELECT i, mb.gid, d.id FROM mb JOIN card USING (i) JOIN xw_release x ON x.mb_release_id = mb.id AND x.in_dump
            JOIN dc_release d ON d.id = x.discogs_release_id WHERE d.master_id = card.master OR d.id = card.release
            QUALIFY row_number() OVER (PARTITION BY i ORDER BY x.by_url DESC, x.by_barcode DESC, mb.id, d.id) = 1),
        linked AS (SELECT rg_gid, entry, mb_release gid, dc_release::int id FROM {tsv(verdicts)} WHERE verdict IN ('same', 'edition')
            QUALIFY row_number() OVER (PARTITION BY rg_gid, entry ORDER BY mb_release, dc_release::int) = 1)
        SELECT card.i, coalesce(x.gid, l.gid, (SELECT arg_min(gid, id) FROM mb WHERE mb.i = card.i)),
            coalesce(x.id, l.id, card.release, m.main_release_id)
        FROM card LEFT JOIN crossed x USING (i) LEFT JOIN linked l USING (rg_gid, entry) LEFT JOIN dc_master m ON m.id = card.master
        ORDER BY 1""").fetchall()]


# --- count ---


def read_answers(folder):
    """What a reader said about each album and entry. The key of its cards is in the folder beside it, where make_cards.py put it."""
    cards = rows(os.path.join(folder, os.pardir, "cards", "key.tsv"), ("answer", *LINK))
    key, out = {r["answer"]: (r["rg_gid"], r["entry"]) for r in cards}, {}
    for path in sorted(glob.glob(os.path.join(folder, "*.tsv"))):
        with open(path) as f:
            for n, line in enumerate(f, 1):
                fields = line.rstrip("\n").split("\t")
                if len(fields) != 4 or fields[0] not in key or fields[1] not in ANSWERS or fields[3] not in ("sure", "unsure") or fields[0] in out:
                    raise SystemExit(f"{path}:{n}: not an answer: {line.strip()[:80]!r}")
                out[fields[0]] = fields[1]
    if set(out) != set(key):
        raise SystemExit(f"{folder}: {len(set(key) - set(out))} cards have no answer")
    return {key[card]: answer for card, answer in out.items()}


def exact(wrong, n):
    """The exact 95% interval (Clopper and Pearson) for `wrong` of `n`."""
    def at_most(k, p):
        return sum(math.exp(math.lgamma(n + 1) - math.lgamma(i + 1) - math.lgamma(n - i + 1) + i * math.log(p) + (n - i) * math.log1p(-p))
                   for i in range(k + 1))

    def edge(below):
        low, high = 1e-12, 1 - 1e-12
        for _ in range(100):
            middle = (low + high) / 2
            low, high = (middle, high) if below(middle) else (low, middle)
        return low

    return (edge(lambda p: 1 - at_most(wrong - 1, p) < 0.025) if wrong else 0.0,
            edge(lambda p: at_most(wrong, p) > 0.025) if wrong < n else 1.0)


def rate(sizes, wrong):
    """The share of wrong links in the build with its 95% range: the groups' shares, weighted by size, and their exact ranges put
    together (MOVER). `sizes` is {group: (links, cards)}, `wrong` {group: cards}."""
    total = sum(links for links, _ in sizes.values())
    share = below = above = 0.0
    for group, (links, cards) in sizes.items():
        weight, found = links / total, wrong.get(group, 0) / cards
        low, high = exact(wrong.get(group, 0), cards)
        share += weight * found
        below += (weight * (found - low)) ** 2
        above += (weight * (high - found)) ** 2
    return share, max(0.0, share - below ** 0.5), share + above ** 0.5


def read_draw(d):
    """The groups with their links and cards, and what is on each card, which has to add up."""
    sizes = {r["group"]: (int(r["links"]), int(r["cards"])) for r in rows(os.path.join(d, "sizes.tsv"), ("group", "links", "cards"))}
    listed = rows(os.path.join(d, "secret", "kinds.tsv"), KIND)
    kinds = {place(r): r for r in listed}
    known = Counter(known_kind(r["kind"]) for r in kinds.values())
    del known[None]
    drawn = Counter(r["group"] for r in kinds.values() if not known_kind(r["kind"]))
    if len(kinds) != len(listed) or known != dict.fromkeys(KNOWN_KINDS, KNOWN_EACH) or drawn != {g: cards for g, (_, cards) in sizes.items()}:
        raise SystemExit(f"{d} is not a whole draw: {dict(known)}, {dict(drawn)}")
    return sizes, kinds


def first_count(kinds, first):
    """What the first reader said, if the reading counts, and the links to read twice more: all that it does not call the same, and the first that
    it does."""
    said = read_answers(first)
    if set(said) != set(kinds):
        raise SystemExit(f"{first} is not about the cards of this draw")
    known = {k: known_kind(r["kind"]) for k, r in kinds.items() if known_kind(r["kind"])}
    accepted = sum(said[k] == "same" for k, kind in known.items() if kind == "known wrong")
    refused = sum(said[k] != "same" for k, kind in known.items() if kind == "known right")
    print(f"known wrong and accepted: {accepted}, known right and refused: {refused}; at most {MAX_MISTAKES} of each may be")
    if max(accepted, refused) > MAX_MISTAKES:
        raise SystemExit("the reading does not count, and there is no rate")
    drawn = sorted((k for k in kinds if k not in known), key=lambda k: kinds[k]["order"])
    return said, [k for k in drawn if said[k] != "same"], [k for k in drawn if said[k] == "same"][:READ_AGAIN]


def second_readings(first, folders, again):
    """The answers of the two other readers: the first one's model again, and a model of another vendor."""
    reader = lambda folder: os.path.basename(os.path.realpath(folder))
    others = [f for f in folders if reader(f) != reader(first)]
    if len(folders) != 2 or len(others) != 1 or reader(others[0]).split("-")[0] == reader(first).split("-")[0]:
        raise SystemExit(f"the second reading takes two folders: {reader(first)} again, and a model of another vendor")
    if os.path.realpath(first) in map(os.path.realpath, folders):
        raise SystemExit(f"{first} is the first reading, and cannot be the second as well")
    readings = [read_answers(f) for f in folders]
    if any(set(r) != set(again) for r in readings):
        raise SystemExit("the second reading is not about the cards of deck2.tsv")
    return readings


def count(a):
    sizes, kinds = read_draw(a.dir)
    said, doubted, checked = first_count(kinds, a.first)
    again = [*doubted, *checked]
    if not a.second:
        deck = {place(r): r for r in rows(os.path.join(a.dir, "deck.tsv"), LINK)}
        random.Random(sha256(os.path.join(a.dir, "deck.tsv"))).shuffle(again)
        write(os.path.join(a.dir, "deck2.tsv"), LINK, [deck[k] for k in again])
        print(f"{len(doubted)} links are not the same; deck2.tsv has them and {len(checked)} that are, for two more readers")
        return
    readings = [said, *second_readings(a.first, a.second, again)]
    wrong = [k for k in again if sum(r[k] == "same" for r in readings) < 2]
    by_group = Counter(kinds[k]["group"] for k in wrong)
    share, low, high = rate(sizes, by_group)
    links = sum(n for n, _ in sizes.values())
    print(f"{len(wrong)} of {sum(n for _, n in sizes.values()):,} cards are wrong: {share:.3%} of the links ({low:.3%} to {high:.3%}), "
          f"about {share * links:,.0f} of {links:,} ({low * links:,.0f} to {high * links:,.0f})")
    print(f"{len(set(wrong) & set(checked))} of the {len(checked)} links that the first reader called the same are wrong")
    print("group\tlinks\tcards\twrong\t95% range")
    for group, (n, cards) in sizes.items():
        print(f"{group}\t{n}\t{cards}\t{by_group[group]}\t" + " to ".join(f"{x:.2%}" for x in exact(by_group[group], cards)))
    for k in wrong:
        print(*k, kinds[k]["group"], *(r[k] for r in readings), sep="\t")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(required=True)
    p = sub.add_parser("tables")
    p.set_defaults(run=export_tables)
    p.add_argument("tables")
    p = sub.add_parser("links")
    p.set_defaults(run=list_links)
    p.add_argument("--tables", required=True)
    p.add_argument("--album-links", required=True, help="from `atlas-reader links`")
    p.add_argument("--redirects", required=True, help="from `atlas-reader links`")
    p.add_argument("--link-log", required=True, help="from `atlas-compiler compile --link-log`")
    p.add_argument("--verdicts", required=True, help="the verdicts of the build")
    p.add_argument("--new-links", required=True, help="new_links.tsv of the build")
    p.add_argument("--out", required=True)
    p = sub.add_parser("risk")
    p.set_defaults(run=sort_by_risk)
    p.add_argument("links")
    p.add_argument("tables")
    p.add_argument("--parts", type=int, default=12, help="how many pieces to work in, to save memory")
    p.add_argument("--threads", type=int, default=4)
    p.add_argument("--out", required=True)
    p = sub.add_parser("draw")
    p.set_defaults(run=draw)
    p.add_argument("risk")
    p.add_argument("tables")
    p.add_argument("--cards", required=True, help="TSV: how many cards each risk group gets")
    p.add_argument("--known", required=True, help="TSV: the known cases to hide among them")
    p.add_argument("--verdicts", required=True, help="the verdicts of the build")
    p.add_argument("--out", required=True, help="a new folder")
    p = sub.add_parser("count")
    p.set_defaults(run=count)
    p.add_argument("dir", help="the folder of the draw")
    p.add_argument("--first", required=True, help="folder with the first reader's answers, beside its cards")
    p.add_argument("--second", action="append", default=[], help="the same for the cards of deck2.tsv; give it twice")
    a = ap.parse_args()
    a.run(a)


if __name__ == "__main__":
    main()
