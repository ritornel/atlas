"""python3 -m unittest discover -s scripts"""
import importlib.util, os, struct, subprocess, sys, tempfile, unittest
from collections import defaultdict


def script(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), os.path.join(os.path.dirname(__file__), name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


wikidata = script("fetch-wikidata")
acousticbrainz = script("pack-acousticbrainz")


class Wikidata(unittest.TestCase):
    def test_an_item_is_one_line_with_all_its_values(self):
        items = defaultdict(lambda: defaultdict(set))
        entity, picture = "<http://www.wikidata.org/entity/Q%d>", f"<{wikidata.PICTURE}Two%20Tides_live.jpg>"
        head = "?item\t?id\t?image\t?article\t?human\n"
        wikidata.add(items, "mbids", head + f'{entity % 7}\t"b"\t{picture}\t<{wikidata.ARTICLE}Tide_%28band%29>\t\n'
                     f'{entity % 7}\t"a"\t\t\t\n{entity % 8}\t"c"\t\t\t"1"^^<http://www.w3.org/2001/XMLSchema#integer>\n')
        wikidata.add(items, "discogs_ids", head + f'{entity % 7}\t"12"\t\t\t\n')
        self.assertEqual(list(wikidata.lines(items)), [
            wikidata.COLUMNS,
            ("Q7", "a|b", "12", "Two Tides live.jpg", "Tide_(band)", "0"),
            ("Q8", "c", "", "", "", "1"),
        ])


class AcousticBrainz(unittest.TestCase):
    def rows(self, kind, *lines):
        return acousticbrainz.first_submissions(iter(["mbid,submission_offset," + ",".join(acousticbrainz.KINDS[kind][0]), *lines]), kind)

    def test_the_first_submission_of_each_recording_is_packed(self):
        a, b = "a" * 32, "b" * 32
        packed = b"".join(acousticbrainz.pack(
            self.rows("rhythm", f"{a},1,90,1,1", f"{a},0,120.04,1.5,4.25", f"{a},2,99,1,1", "no-mbid,0,1,1,1"),
            self.rows("tonal", f"{b},0,F#,minor", f"{a},0,H,major"),
            self.rows("lowlevel", f"{a},0,-0.5,nan")))
        none = 65535
        self.assertEqual(packed,
                         struct.pack("<16sHBhHHH", bytes.fromhex(a), 1200, 255, -50, none, 150, 425)
                         + struct.pack("<16sHBhHHH", bytes.fromhex(b), none, 6 << 2 | 1, -32768, none, none, none))
        self.assertEqual(len(packed), 2 * 27)

    def test_an_archive_that_cannot_be_read_stops_the_script(self):
        with tempfile.TemporaryDirectory() as folder:
            run = subprocess.run([sys.executable, acousticbrainz.__file__, folder], capture_output=True, text=True, timeout=30)
        self.assertNotEqual(run.returncode, 0)
        self.assertIn("could not be read to its end", run.stderr)


if __name__ == "__main__":
    unittest.main()
