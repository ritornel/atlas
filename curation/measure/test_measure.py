"""uv run --with duckdb==2.0.1 python -m unittest discover -s curation/measure"""
import contextlib, csv, io, os, sys, tempfile, unittest
from unittest import mock

sys.path.insert(0, os.path.dirname(__file__))
import measure


def gid(n):
    return f"{n:08x}-0000-4000-8000-000000000000"


def run(*args):
    """What `measure.py` prints for these arguments."""
    out = io.StringIO()
    with mock.patch.object(sys, "argv", ["measure.py", *map(str, args)]), contextlib.redirect_stdout(out):
        measure.main()
    return out.getvalue()


class Measure(unittest.TestCase):
    """Four invented albums: 1 fits its master, 2 is one release of master 20, 3 fits only by lengths, 4 has no release."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = tmp.name
        self.tables = self.path("tables")
        os.mkdir(self.tables)
        c = measure.connect()
        uuid = lambda n: f"'{gid(n)}'::uuid"
        tables = {
            "mb_release_group (id, gid, type)": [f"({n}, {uuid(n)}, 1)" for n in (1, 2, 3, 4)],
            "mb_release (id, gid, release_group)": [f"({n}, {uuid(n + 100)}, {n - 10})" for n in (11, 12, 13)],
            "mb_medium (id, release, position)": [f"({n + 10}, {n}, 1)" for n in (11, 12, 13)],
            "mb_track (medium, position, name, length, is_data_track)":
                [f"({m}, {i}, '{t}', {200_000 + i * 1000}, false)" for m, side in ((21, "Tide"), (22, "Mole (Mix)"), (23, "Pier"))
                 for i, t in enumerate((f"{side} One", f"{side} Two", f"{side} Three"), 1)] + ["(21, 4, 'Video', 1, true)"],
            "xw_release (mb_release_id, discogs_release_id, by_url, by_barcode, in_dump)": ["(11, 102, true, false, true)", "(11, 101, false, true, true)"],
            "dc_master (id, main_release_id)": ["(10, 101)", "(20, 201)"],
            "dc_release (id, master_id)": ["(101, 10)", "(102, 10)", "(201, 20)", "(202, 20)", "(301, NULL)"],
            "dc_release_track (release_id, seq, position, title, duration_s)":
                [f"({r}, {i}, '{i}', '{t}', {200 + i})" for r, side in ((101, "TIDE"), (102, "Tide"), (201, "Mole"), (202, "Mole [mix]"), (301, "Steg"))
                 for i, t in enumerate((f"{side} One", f"{side} Two", f"{side} Three"), 1)] + ["(101, 0, '', 'Side A', 0)"],
        }
        for name, values in tables.items():
            path = os.path.join(self.tables, name.split()[0] + ".parquet")
            c.execute(f"COPY (SELECT * FROM (VALUES {', '.join(values)}) {name}) TO '{path}' (FORMAT parquet)")

    def path(self, *name):
        return os.path.join(self.dir, *name)

    def write(self, name, *lines):
        with open(self.path(name), "w") as f:
            f.writelines("\t".join(map(str, line)) + "\n" for line in lines)
        return self.path(name)

    def links(self):
        verdict = ("rg_gid", "entry", "verdict")
        run("links", "--tables", self.tables, "--out", self.path("links.parquet"),
            "--album-links", self.write("album_links.tsv", ("album", "master", "derived"), (f"m:{gid(1)}", 10, ""), (f"m:{gid(2)}", "", ""), (f"m:{gid(3)}", "", "dr:301")),
            "--redirects", self.write("redirects.tsv", ("entry", "album"), ("dm:10", f"m:{gid(1)}"), ("dr:102", f"m:{gid(1)}"), ("dr:202", f"m:{gid(2)}"), ("dr:301", f"m:{gid(3)}"), ("dm:20", f"m:{gid(4)}")),
            "--link-log", self.write("log.tsv", (f"m:{gid(1)}", "e", 10), (f"m:{gid(2)}", "r", 202), (f"m:{gid(3)}", "r", 301), (f"m:{gid(3)}", "s", 999)),
            "--verdicts", self.write("verdicts.tsv", verdict, (gid(2), "dr:202", "edition"), (gid(2), "dm:20", "holds")),
            "--new-links", self.write("new_links.tsv", ("rg_gid", "entry")))
        return self.path("links.parquet")

    def risk(self):
        run("risk", self.links(), self.tables, "--parts", 2, "--out", self.path("risk.parquet"))
        return self.path("risk.parquet")

    def test_every_tie_is_one_row(self):
        found = measure.connect().execute(f"SELECT * FROM '{self.links()}'").fetchall()
        self.assertEqual(found, [
            (gid(1), "dm:10", "crosswalk", "credits"),  # its address and that of its release 102 are the same tie
            (gid(2), "dr:202", "edition", "credits"),  # stays a release, though it has a master
            (gid(3), "dr:301", "derived", "credits"),  # the set 999 is no tie
            (gid(4), "dm:20", "crosswalk", "address"),
        ])

    def test_groups_by_how_well_the_tracks_fit(self):
        with mock.patch.object(measure, "RISK", "concat_ws(' ', round(best, 2), round(main, 2), round(lengths, 2))"):
            fits = dict(measure.connect().execute(f"SELECT entry, risk FROM '{self.risk()}'").fetchall())
        # No title of 301 fits, but all lengths do. Nothing is known about the album without a release.
        self.assertEqual(fits, {"dm:10": "1.0 1.0", "dr:202": "1.0 1.0", "dr:301": "0.0 0.0 1.0", "dm:20": ""})
        groups = dict(measure.connect().execute(f"SELECT entry, risk[:1] FROM '{self.risk()}'").fetchall())
        self.assertEqual(groups, {"dm:10": "8", "dr:202": "E", "dr:301": "9", "dm:20": "1"})

    @mock.patch.object(measure, "KNOWN_EACH", 1)
    def test_the_draw_is_fixed_by_the_links_and_shows_the_crosswalks_pair(self):
        risk = self.risk()
        groups = [g for g, in measure.connect().execute(f"SELECT DISTINCT risk FROM '{risk}' WHERE entry <> 'dm:20'").fetchall()]
        cards = self.write("cards.tsv", ("group", "cards"), *((g, 1) for g in groups))
        right, wrong = (gid(8), "dm:8", gid(98), 8, "known right (URL)"), (gid(9), "dm:9", gid(99), 9, "known wrong, set or part")
        known = self.write("known.tsv", measure.KNOWN, right, wrong)
        # Nothing but a reader ties 2 and 202. The crosswalk's pair goes before a reader's.
        pair = ("rg_gid", "entry", "verdict", "mb_release", "dc_release")
        verdicts = self.write("verdicts.tsv", pair, (gid(2), "dr:202", "edition", gid(77), 202), (gid(1), "dm:10", "same", gid(77), 101), (gid(3), "dr:301", "part", gid(77), 301))
        draw = lambda known, out: run("draw", risk, self.tables, "--cards", cards, "--known", known, "--verdicts", verdicts, "--out", self.path(out))
        decks = []
        for out in ("a", "b"):
            self.assertIn("1 links left out", draw(known, out))
            with open(self.path(out, "deck.tsv")) as f:
                decks.append(f.read())
        self.assertEqual(decks[0], decks[1])
        self.assertNotIn("known", decks[0])
        shown = {r["entry"]: (r["mb_release"], r["dc_release"]) for r in csv.DictReader(io.StringIO(decks[0]), delimiter="\t")}
        self.assertEqual(shown, {"dm:10": (gid(111), "102"), "dr:202": (gid(77), "202"), "dr:301": (gid(113), "301"), "dm:8": (gid(98), "8"), "dm:9": (gid(99), "9")})
        for cases, why in (([right], "different cases"), ([right, right, wrong], "different cases"), ([right, (gid(1), "dm:10", gid(111), 102, "known wrong")], "were drawn")):
            with self.assertRaisesRegex(SystemExit, why):
                draw(self.write("other.tsv", measure.KNOWN, *cases), "c")

    def test_a_group_without_cards_stops_the_draw(self):
        cards = self.write("cards.tsv", ("group", "cards"), ("8 fits", 1))
        known = self.write("known.tsv", measure.KNOWN)
        with self.assertRaisesRegex(SystemExit, "does not fit the groups"):
            run("draw", self.risk(), self.tables, "--cards", cards, "--known", known, "--verdicts", self.path("verdicts.tsv"), "--out", self.path("draw"))


@mock.patch.object(measure, "KNOWN_EACH", 2)
class Count(unittest.TestCase):
    """Ten drawn links in two groups, two known wrong pairs and two known right ones."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = tmp.name
        self.cards = {f"{n}A": (gid(n), f"dm:{n}") for n in range(1, 15)}
        link = lambda place: dict(dict.fromkeys(measure.LINK, ""), rg_gid=place[0], entry=place[1])
        os.makedirs(self.path("secret"))
        self.key("read1", self.cards)
        measure.write(self.path("deck.tsv"), measure.LINK, map(link, self.cards.values()))
        kinds = ["credits"] * 10 + ["known wrong", "known wrong, set or part"] + ["known right", "known right (URL)"]
        measure.write(self.path("secret", "kinds.tsv"), measure.KIND, [
            dict(rg_gid=place[0], entry=place[1], kind=kind, group=("" if "known" in kind else "a" if n < 5 else "b"), order=f"{n:02}")
            for n, (place, kind) in enumerate(zip(self.cards.values(), kinds))])
        measure.write(self.path("sizes.tsv"), ("group", "links", "cards"), [dict(group="a", links=900, cards=5), dict(group="b", links=100, cards=5)])

    def path(self, *name):
        return os.path.join(self.dir, *name)

    def key(self, reading, cards):
        columns = ("answer", *measure.LINK)
        os.makedirs(self.path(reading, "cards"))
        measure.write(self.path(reading, "cards", "key.tsv"), columns, [dict(dict.fromkeys(columns, ""), answer=card, rg_gid=g, entry=e) for card, (g, e) in cards.items()])

    def answer(self, reader, cards, **other):
        os.makedirs(self.path(reader), exist_ok=True)
        with open(self.path(reader, "001.tsv"), "w") as f:
            f.writelines(f"{card}\t{other.get('c' + card, 'same')}\tx\tsure\n" for card in cards)
        return self.path(reader)

    def first(self, **other):
        return self.answer("read1/gpt-astra", self.cards, **{"c11A": "related", "c12A": "holds", **other})

    def test_a_link_is_wrong_if_two_of_three_say_so(self):
        first = self.first(c1A="holds", c6A="part")
        self.assertIn("2 links are not the same; deck2.tsv has them and 8 that are", run("count", self.dir, "--first", first))
        again = {f"{n}A": (gid(n), f"dm:{n}") for n in range(1, 11)}
        self.key("read2", again)
        two = self.answer("read2/gpt-astra", again, c1A="holds", c6A="same", c3A="related")
        three = self.answer("read2/claude-fable", again, c1A="unclear", c6A="same", c3A="related")
        out = run("count", self.dir, "--first", first, "--second", two, "--second", three)
        # 1 and 3 in group a, which has 900 of the 1,000 links: 0.9 * 2 / 5.
        self.assertIn("2 of 10 cards are wrong: 36.000% of the links", out)
        self.assertIn("1 of the 8 links that the first reader called the same are wrong", out)
        self.assertIn("a\t900\t5\t2\t5.27% to 85.34%", out)
        self.assertIn("b\t100\t5\t0\t0.00% to 52.18%", out)

    def test_the_second_reading_takes_two_other_readings(self):
        first = self.first()
        again = {f"{n}A": (gid(n), f"dm:{n}") for n in range(1, 11)}
        self.key("read2", again)
        astra, fable, opus = (self.answer(f"read2/{reader}", again) for reader in ("gpt-astra", "claude-fable", "claude-opus"))
        sol = self.answer("read2/gpt-sol", again)
        for two in ([astra], [astra, astra], [fable, opus], [astra, sol], [first, fable]):
            with self.assertRaisesRegex(SystemExit, "second"):
                run("count", self.dir, "--first", first, *(x for folder in two for x in ("--second", folder)))
        self.assertIn("0 of 10 cards are wrong", run("count", self.dir, "--first", first, "--second", fable, "--second", astra))

    def test_a_draw_that_lost_a_card_does_not_count(self):
        first = self.first()
        with open(self.path("secret", "kinds.tsv")) as f:
            lines = f.readlines()
        for left in (lines[:-1], lines[:1] + lines[2:], lines + lines[-1:]):
            with open(self.path("secret", "kinds.tsv"), "w") as f:
                f.writelines(left)
            with self.assertRaisesRegex(SystemExit, "not a whole draw"):
                run("count", self.dir, "--first", first)

    def test_a_reader_who_accepts_known_wrong_pairs_does_not_count(self):
        with mock.patch.object(measure, "MAX_MISTAKES", 0), self.assertRaisesRegex(SystemExit, "does not count"):
            run("count", self.dir, "--first", self.first(c11A="same"))

    def test_every_card_needs_an_answer(self):
        with self.assertRaisesRegex(SystemExit, "1 cards have no answer"):
            run("count", self.dir, "--first", self.answer("read1/gpt-astra", list(self.cards)[1:]))
        with self.assertRaisesRegex(SystemExit, "not an answer"):
            run("count", self.dir, "--first", self.first(c1A="maybe"))


if __name__ == "__main__":
    unittest.main()
