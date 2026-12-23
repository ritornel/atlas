"""python3 -m unittest discover -s curation/code-links"""
import os, sys, tempfile, unittest
from collections import Counter
from contextlib import redirect_stdout
from io import StringIO
from unittest import mock

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import make_cards, merge_answers as merge

LINK = {"rg_gid": "g1", "entry": "dm:1", "mb_release": "r1", "dc_release": "11", "mb_print": "m", "dc_print": "d", "shares": "barcode", "why": "last link"}


class Merge(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = tmp.name

    def path(self, *parts):
        path = os.path.join(self.dir, *parts)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        return path

    def cards(self, name, *links):
        with open(self.path(name, "cards", "key.tsv"), "w") as f:
            f.write("\t".join(("answer", *merge.LINK)) + "\n")
            for n, link in enumerate(links, 1):
                f.write("\t".join((f"{n}A", *(dict(LINK, **link)[c] for c in merge.LINK))) + "\n")

    def answer(self, name, reader, *lines, file="001"):
        with open(self.path(name, reader, f"{file}.tsv"), "w") as f:
            f.writelines(f"{line}\n" for line in lines)

    def verdicts(self, *rows):
        with open(self.path("verdicts.tsv"), "w") as f:
            f.write("\t".join(merge.COLUMNS) + "\n")
            f.writelines("\t".join(dict(LINK, read_by="claude-opus+gpt-astra", better="", **r)[c] for c in merge.COLUMNS) + "\n" for r in rows)

    def merge(self, *dirs):
        verdicts, todo, doubtful = self.path("verdicts.tsv"), self.path("todo.tsv"), self.path("doubtful.tsv")
        args = ["merge", *(self.path(d) for d in dirs), "--verdicts", verdicts, "--disagree", todo, "--doubtful", doubtful]
        with mock.patch.object(sys, "argv", args), redirect_stdout(StringIO()):
            merge.main()
        return [(r["entry"], r["dc_release"], r["verdict"]) for r in merge.rows(verdicts, merge.COLUMNS)], len(merge.rows(todo, merge.LINK))

    def test_a_right_link_needs_two_readers_to_go(self):
        self.verdicts({"verdict": "same"})
        self.cards("read1", {"why": "read before"})
        self.answer("read1", "claude-opus", "1A\tdifferent\tx")
        self.answer("read1", "claude-opus", "1A\tdifferent\tx", file="copy")
        self.assertEqual(self.merge("read1"), ([("dm:1", "11", "same")], 1))
        self.answer("read1", "claude-sonnet", "1A\tsame\tx")
        self.answer("read1", "gpt-astra", "1A\tunclear\tx")
        self.assertEqual(self.merge("read1"), ([("dm:1", "11", "same")], 1))
        self.answer("read1", "gpt-astra", "1A\trelated\tx")
        self.assertEqual(self.merge("read1"), ([("dm:1", "11", "related")], 0))

    def test_a_verdict_replaces_only_one_on_the_same_two_releases(self):
        # Release 12 was read as the same album under dm:1 and has moved to dm:2 since.
        self.verdicts({"entry": "dm:2", "dc_release": "12", "verdict": "same"})
        self.cards("read1", {"why": "read before"})
        self.answer("read1", "claude-opus", "1A\tdifferent\tx")
        self.answer("read1", "claude-sonnet", "1A\tdifferent\tx")
        both = [("dm:1", "11", "different"), ("dm:2", "12", "same")]
        self.assertEqual(self.merge("read1"), (both, 0))
        self.cards("read2", {"entry": "dm:2", "dc_release": "12", "why": "read before"})
        self.answer("read2", "claude-opus", "1A\tsame\tx")
        self.assertEqual(self.merge("read2"), (both, 0))

    def test_a_right_link_overrules_refusals_on_its_album_and_entry(self):
        self.verdicts({"dc_release": "12", "verdict": "different"}, {"entry": "dm:2", "dc_release": "13", "verdict": "part"})
        self.cards("read1", {"why": "read before"}, {"dc_release": "14"})
        for reader in ("claude-opus", "claude-sonnet"):
            self.answer("read1", reader, "1A\tsame\tx", "2A\tdifferent\tx")
        self.assertEqual(self.merge("read1"), ([("dm:1", "11", "same"), ("dm:2", "13", "part")], 0))

    def test_an_old_list_does_not_undo_a_right_link(self):
        self.verdicts({"verdict": "same"})
        self.cards("read0", {"dc_release": "12"})
        self.answer("read0", "claude-opus", "1A\tdifferent\tx")
        self.assertEqual(self.merge("read0"), ([("dm:1", "11", "same")], 1))
        self.cards("read1", {"why": "last link"})
        self.answer("read1", "claude-opus", "1A\tdifferent\tx")
        self.assertEqual(self.merge("read1"), ([("dm:1", "11", "same")], 1))
        self.answer("read1", "claude-opus", "1A\tunclear\tx")
        self.answer("read1", "claude-sonnet", "1A\tunclear\tx")
        self.assertEqual(self.merge("read1"), ([("dm:1", "11", "same")], 1))

    def test_cards_from_before_a_right_link_changed_are_not_taken(self):
        for n, (row, card) in enumerate((({}, {"entry": "dm:9"}), ({"mb_print": "new"}, {}), ({"mb_print": "?new", "dc_print": "?d"}, {}), ({"mb_print": "", "dc_print": ""}, {}))):
            self.verdicts(dict(row, verdict="same"))
            self.cards(f"read{n}", card)
            for reader in ("claude-opus", "gpt-astra"):
                self.answer(f"read{n}", reader, "1A\tdifferent\tx")
            with self.assertRaises(SystemExit):
                self.merge(f"read{n}")
        # A card for what the list asks about is.
        self.verdicts({"verdict": "same", "mb_print": "?m", "dc_print": "?d"})
        self.cards("read9", {"why": "read before"})
        self.answer("read9", "claude-opus", "1A\tsame\tx")
        self.assertEqual(self.merge("read9"), ([("dm:1", "11", "same")], 0))

    def test_a_lapsed_refusal_can_become_unclear(self):
        self.verdicts({"verdict": "different", "mb_print": "?m", "dc_print": "?d"})
        self.cards("read1", {"why": "read before"})
        self.answer("read1", "claude-opus", "1A\tunclear\tx")
        self.assertEqual(self.merge("read1"), ([("dm:1", "11", "different")], 1))
        self.answer("read1", "gpt-astra", "1A\tunclear\tx")
        self.assertEqual(self.merge("read1"), ([("dm:1", "11", "unclear")], 0))

    def test_a_card_no_one_answered_is_read_once_more(self):
        self.cards("read1", {}, {"entry": "dm:2", "dc_release": "12"})
        self.answer("read1", "claude-opus", "1A\tdifferent\tx")
        self.assertEqual(self.merge("read1"), ([("dm:1", "11", "different")], 1))

    def test_a_link_by_url_goes_for_two_vendors_and_a_better_one(self):
        def pass_(no, better, readers=("claude-opus", "gpt-astra"), before="unclear", mb_print="m"):
            self.setUp()
            self.verdicts({"entry": "dm:3", "dc_release": "13", "verdict": before, "mb_print": mb_print}, {"dc_release": "14", "verdict": "part"})
            self.cards("read1", {"shares": "url"}, *([{"entry": "dm:2", "dc_release": "12", "shares": ""}] if better else []))
            for reader in readers:
                self.answer("read1", reader, f"1A\t{no}\tx", *([f"2A\t{better}\tx"] if better else []))
            verdicts, todo = self.merge("read1")
            rows = merge.rows(self.path("verdicts.tsv"), merge.COLUMNS)
            return verdicts[:-1], todo, len(merge.rows(self.path("doubtful.tsv"), merge.COLUMNS)), [r["better"] for r in rows if r["better"]]

        old, gone = ("dm:1", "14", "part"), ("dm:1", "11", "related")
        self.assertEqual(pass_("related", "same"), ([gone, old, ("dm:2", "12", "same")], 0, 0, ["dm:2"]))
        self.assertEqual(pass_("related", "same", ("claude-opus", "claude-sonnet")), ([old, ("dm:2", "12", "same")], 1, 0, []))
        # The link stays, and nothing refuses it, or it would be listed each month.
        kept = ("dm:1", "11", "unclear")
        self.assertEqual(pass_("related", ""), ([kept], 0, 1, []))
        self.assertEqual(pass_("related", "different"), ([kept, ("dm:2", "12", "different")], 0, 1, []))
        self.assertEqual(pass_("same", ""), ([("dm:1", "11", "same")], 0, 0, []))
        # What was read as the album before is a better one too, unless it has to be read again.
        self.assertEqual(pass_("related", "", before="same"), ([gone, old], 0, 0, ["dm:3"]))
        self.assertEqual(pass_("related", "", before="same", mb_print="?m"), ([kept], 0, 1, []))

    def test_a_link_by_url_goes_if_the_entry_is_known_to_be_another_album(self):
        def pass_(link="holds", its_album="same", readers=("claude-opus", "gpt-astra"), before=None):
            self.setUp()
            self.verdicts(*([dict(before, rg_gid="g2", mb_release="r2")] if before else []))
            self.cards("read1", {"shares": "url"}, *([] if before else [{"rg_gid": "g2", "mb_release": "r2", "shares": ""}]))
            for reader in readers:
                self.answer("read1", reader, f"1A\t{link}\tx", *([] if before else [f"2A\t{its_album}\tx"]))
            verdicts, todo = self.merge("read1")
            doubtful = len(merge.rows(self.path("doubtful.tsv"), merge.COLUMNS))
            return [v for _, _, v in verdicts], todo, doubtful

        self.assertEqual(pass_(), (["holds", "same"], 0, 0))
        self.assertEqual(pass_(before={"verdict": "same"}), (["holds", "same"], 0, 0))
        # Two readers of one vendor, an album that is not it either, or one read on another entry.
        self.assertEqual(pass_(readers=("claude-opus", "claude-sonnet")), (["same"], 1, 0))
        self.assertEqual(pass_(its_album="related"), (["unclear", "related"], 0, 1))
        self.assertEqual(pass_(before={"verdict": "holds"}), (["unclear", "holds"], 0, 1))
        self.assertEqual(pass_(before={"verdict": "same", "entry": "dm:2"}), (["unclear", "same"], 0, 1))
        # One that has to be read again itself, or is gone.
        self.assertEqual(pass_(before={"verdict": "same", "mb_print": "?m", "dc_print": "?d"}), (["unclear", "same"], 0, 1))
        self.assertEqual(pass_(before={"verdict": "same", "mb_print": "", "dc_print": ""}), (["unclear", "same"], 0, 1))
        # What may be the album stays, whoever else has the entry.
        self.assertEqual(pass_(link="same"), (["same", "same"], 0, 0))
        self.assertEqual(pass_(link="unclear"), (["same"], 1, 0))

    def test_a_doubtful_link_is_left_as_unclear(self):
        self.verdicts({"verdict": "same"})
        self.cards("read1", {"shares": "url"})
        for reader in ("claude-opus", "gpt-astra"):
            self.answer("read1", reader, "1A\tdifferent\tx")
        self.assertEqual(self.merge("read1"), ([("dm:1", "11", "unclear")], 0))
        self.assertEqual(len(merge.rows(self.path("doubtful.tsv"), merge.COLUMNS)), 1)

    def test_a_link_is_not_doubtful_if_another_pair_of_it_is_right(self):
        self.verdicts({"dc_release": "12", "verdict": "same"})
        self.cards("read1", {"shares": "url"})
        for reader in ("claude-opus", "gpt-astra"):
            self.answer("read1", reader, "1A\tdifferent\tx")
        self.assertEqual(self.merge("read1"), ([("dm:1", "11", "different"), ("dm:1", "12", "same")], 0))
        self.assertEqual(merge.rows(self.path("doubtful.tsv"), merge.COLUMNS), [])

    def test_a_new_edition_takes_two_vendors(self):
        self.verdicts({"entry": "dr:12", "dc_release": "12", "verdict": "edition"})
        self.cards("read1", {"entry": "dr:11", "shares": "url", "why": "new edition"}, {"entry": "dr:13", "dc_release": "13", "shares": "url", "why": "new edition"})
        self.answer("read1", "claude-opus", "1A\tsame\tx", "2A\trelated\tx")
        self.answer("read1", "claude-sonnet", "1A\tsame\tx", "2A\trelated\tx")
        self.assertEqual(self.merge("read1"), ([("dr:12", "12", "edition")], 2))
        self.answer("read1", "gemini-neon", "1A\tsame\tx", "2A\trelated\tx")
        self.assertEqual(self.merge("read1"), ([("dr:11", "11", "edition"), ("dr:12", "12", "edition"), ("dr:13", "13", "related")], 0))
        rows = merge.rows(self.path("verdicts.tsv"), merge.COLUMNS)
        self.assertEqual([r["read_by"] for r in rows], ["claude-opus+claude-sonnet+gemini-neon", "claude-opus+gpt-astra", "claude-opus+claude-sonnet+gemini-neon"])
        # An edition does for a better entry.
        self.assertIn(rows[2]["better"], ("dr:11", "dr:12"))

    def test_an_edition_stays_until_two_take_it_back(self):
        def pass_(*answers, shares="", **card):
            self.setUp()
            self.verdicts({"entry": "dr:11", "verdict": "edition", "mb_print": "?m", "dc_print": "?d"})
            self.cards("read1", {"entry": "dr:11", "shares": shares, "why": "read before", **card})
            for reader, answer in zip(("claude-sonnet", "gemini-neon"), answers):
                self.answer("read1", reader, f"1A\t{answer}\tx")
            _, todo = self.merge("read1")
            return todo, *[(r["entry"], r["verdict"], r["read_by"], r["mb_print"]) for r in merge.rows(self.path("verdicts.tsv"), merge.COLUMNS)]

        was = ("dr:11", "edition", "claude-opus+gpt-astra", "?m")
        self.assertEqual(pass_("same", "same"), (0, ("dr:11", "edition", "claude-sonnet+gemini-neon", "m")))
        self.assertEqual(pass_("same"), (1, was))
        self.assertEqual(pass_("related"), (1, was))
        self.assertEqual(pass_("same", "related"), (1, was))
        self.assertEqual(pass_("related", "related"), (0, ("dr:11", "related", "claude-sonnet+gemini-neon", "m")))
        # A card about its whole master, from before it was one, says nothing about it.
        with self.assertRaises(SystemExit):
            pass_("same", "same", entry="dm:1")

    def test_a_refused_release_takes_two_vendors_to_become_an_edition(self):
        self.verdicts({"entry": "dr:11", "verdict": "related", "mb_print": "?m", "dc_print": "?d"}, {"entry": "dr:12", "dc_release": "12", "verdict": "edition"})
        self.cards("read1", {"entry": "dr:11", "why": "read before"}, {"entry": "dr:12", "dc_release": "12", "why": "read as the album"})
        self.answer("read1", "claude-opus", "1A\tsame\tx", "2A\trelated\tx")
        self.assertEqual(self.merge("read1"), ([("dr:11", "11", "related"), ("dr:12", "12", "edition")], 2))
        # The other one goes at the same time. The album is then this one, and not its whole master.
        self.answer("read1", "gemini-neon", "1A\tsame\tx", "2A\trelated\tx")
        self.assertEqual(self.merge("read1"), ([("dr:11", "11", "edition"), ("dr:12", "12", "related")], 0))

    def test_only_who_voted_for_it_is_written_down(self):
        self.verdicts()
        self.cards("read1", {})
        for reader, answer in {"claude-opus": "holds", "claude-sonnet": "same", "gpt-astra": "related"}.items():
            self.answer("read1", reader, f"1A\t{answer}\tx")
        self.merge("read1")
        self.assertEqual([r["read_by"] for r in merge.rows(self.path("verdicts.tsv"), merge.COLUMNS)], ["claude-opus+gpt-astra"])
        self.answer("read1", "reader+tools", "1A\tsame\tx")
        with self.assertRaises(SystemExit):
            self.merge("read1")

    def test_holds_against_part_is_only_another_record(self):
        self.assertEqual(merge.settle({"a": "holds", "b": "part"}, "last link", False), "related")
        self.assertEqual(merge.settle({"a": "holds", "b": "part", "c": "part"}, "last link", False), "part")
        self.assertEqual(merge.settle({"a": "same", "b": "part", "c": "unclear"}, "last link", False), "unclear")
        self.assertIsNone(merge.settle({"a": "same", "b": "part", "c": "same", "d": "part"}, "last link", False))

    def test_nothing_is_written_if_a_file_is_broken(self):
        def refuses(*dirs):
            with open(self.path("verdicts.tsv")) as f:
                before = f.read()
            with self.assertRaises(SystemExit):
                self.merge(*dirs)
            with open(self.path("verdicts.tsv")) as f:
                self.assertEqual(f.read(), before)

        self.verdicts({"verdict": "same"})
        self.cards("read1", {})
        self.answer("read1", "claude-opus", "1A\tsame\tx")
        self.cards("read2", {"dc_print": "changed"})
        refuses("read1", "read2")
        with open(self.path("read3", "cards", "key.tsv"), "w") as f:
            f.write("\t".join(("answer", *merge.LINK)) + "\n")
            f.writelines("\t".join(("1A", *(dict(LINK, dc_release=d)[c] for c in merge.LINK))) + "\n" for d in ("11", "12"))
        refuses("read3")
        for lines in (["1A\tsame", "2A\tsame"], ["1A\tmaybe"], ["1A\tsame", "1A\tpart"]):
            self.answer("read1", "claude-sonnet", *lines)
            refuses("read1")
        self.answer("read1", "claude-sonnet", "1A\tsame")
        self.verdicts({"verdict": "same"}, {"entry": "dm:2", "verdict": "part"})
        refuses("read1")
        self.verdicts({"verdict": "same"})
        with open(self.path("verdicts.tsv"), "a") as f:
            f.write("g2\tdm:2\n")
        refuses("read1")


class Cards(unittest.TestCase):
    def test_a_title_is_matched_once_and_its_mix_counts(self):
        rows = lambda *titles: [(t, 0, t.startswith("I ")) for t in titles]
        mb = rows("Sea", "Sea (dub)", "Track 3")
        self.assertEqual(make_cards.marks(mb, rows("I Sea", "Sea (Dub)", "Sea", "Track 3")), {1: "*", 2: "*"})
        self.assertEqual(make_cards.marks(mb, rows("Sea (Live)", "Tide = Sea")), {1: "*", 0: "~"})
        self.assertEqual(make_cards.marks(rows("Sea (a mix)", "Sea (b mix)"), rows("Sea")), {0: "~"})

    def test_a_card_shows_the_editions_that_fit_best(self):
        rows = lambda *titles: [(t, 0, False) for t in titles]
        tracks = {"a": rows("Sea", "Tide"), "b": rows("Sea"), "1": rows("Sea", "Tide", "Wind", "Reef"), "2": rows("Sea", "Tide (Live)")}
        data = {"tracks": tracks, "releases": {"a": ["a", "b"], "b": ["a", "b"]}, "versions": {"1": ["1", "2"], "2": ["1", "2"]}}
        best = lambda mb, dc, entry="dm:7": make_cards.closest(data, {"mb_release": mb, "dc_release": dc, "entry": entry})
        self.assertEqual(best("b", "1"), ["a", "2"])
        self.assertIsNone(best("a", "2"))
        # A release by itself has no other edition, and nothing fits a list without tracks.
        self.assertEqual(best("b", "1", "dr:1"), ["a", "1"])
        tracks.update({"a": [], "b": []})
        self.assertIsNone(best("b", "1"))

    def test_a_card_for_one_release_does_not_show_its_master(self):
        row = ["Sea (Fog Mix)", "The Tugs", "2006", "UK", "Dub", "Sea", "The Tugs", "2002", "Quay 7", "", "5", "50"]
        data = {"dc": {"2": row}, "tracks": {"a": [], "2": []}, "filed": {"2": ("d50", ("Sea (Fog Mix)", 0))},
                "groups": {"d50": Counter({("Sea (Fog Mix)", 0): 1, ("Sea", 4): 2, ("Sea (Dub)", 2): 1})}}
        card = lambda entry: make_cards.dc_side(data, "A", {"entry": entry, "mb_release": "a", "dc_release": "2"}, False, False)
        self.assertIn("one of 5 editions of: The Tugs — Sea, 2002\n   other editions (tracks): Sea (4) ×2; Sea (Dub) (2)", card("dm:50"))
        self.assertNotIn("edition", card("dr:2"))

    def test_a_card_shows_what_most_of_the_other_editions_are(self):
        one, two = ("Tide, Part One", 9), ("Tide, Part Two", 8)
        def tally(others, **room):
            return make_cards.tally({"filed": {"7": ("d1", one)}, "groups": {"d1": Counter([one, *others])}}, "7", **room)
        self.assertEqual(tally([one] * 9 + [two]), "Tide, Part One (9) ×9; Tide, Part Two (8)")
        self.assertEqual(tally([one] + [two] * 9), "Tide, Part Two (8) ×9; Tide, Part One (9)")
        self.assertEqual(tally([]), "")
        many = [one] * 3 + [(f"Tide {i:02}", 1) for i in range(20)]
        self.assertEqual(tally(many, room=36), "Tide, Part One (9) ×3; Tide 00 (1); and 19 more, under other titles or with other numbers of tracks")

    def test_a_card_can_show_every_track(self):
        rows = [(f"Sea {i}", 0, False) for i in range(30)]
        self.assertIn("(card cut: 18 more rows)", make_cards.track_list(rows))
        self.assertEqual(make_cards.track_list(rows, **make_cards.WHOLE).count("|"), 29)

    def test_a_partial_time_is_not_a_total(self):
        self.assertEqual(make_cards.size([("a", 60, False), ("b", 30, False)]), "2 tracks, 1:30")
        self.assertEqual(make_cards.size([("a", 60, False), ("b", 0, False)]), "2 tracks, 1:00 for only 1 of them")
        self.assertEqual(make_cards.size([("I", 90, True), ("a", 0, False), ("b", 0, False)]), "2 tracks, 1:30 by 1 timed headings")
        self.assertEqual(make_cards.size([("a", 0, False)]), "1 tracks, no lengths")


if __name__ == "__main__":
    unittest.main()
