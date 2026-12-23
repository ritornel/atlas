#!/usr/bin/env python3
"""Fetch what Wikidata says about musicians and bands: their MusicBrainz and Discogs IDs, pictures and English Wikipedia articles.

  scripts/fetch-wikidata.py INPUTS_DIR

Asks QLever's public copy of Wikidata (https://qlever.dev) two questions and writes INPUTS_DIR/wikidata/wikidata_music_entities_all.tsv, with one
line for each item. Several values of one item are separated by `|`.
"""
import csv, io, os, sys, time, urllib.error, urllib.parse, urllib.request
from collections import defaultdict

ENDPOINT = "https://qlever.dev/api/wikidata"
AGENT = os.environ.get("ATLAS_USER_AGENT", "Mozilla/5.0 (compatible; dataset-fetch/1.0)")
PICTURE = "http://commons.wikimedia.org/wiki/Special:FilePath/"
ARTICLE = "https://en.wikipedia.org/wiki/"
IDS = {"mbids": "P434", "discogs_ids": "P1953"}  # MusicBrainz artist ID, Discogs artist ID
COLUMNS = ("qid", "mbids", "discogs_ids", "commons_images", "enwiki_titles", "is_human")
QUERY = """
PREFIX wdt: <http://www.wikidata.org/prop/direct/>
PREFIX wd: <http://www.wikidata.org/entity/>
PREFIX schema: <http://schema.org/>
SELECT ?item ?id ?image ?article ?human WHERE {
  ?item wdt:%s ?id .
  OPTIONAL { ?item wdt:P18 ?image }
  OPTIONAL { ?article schema:about ?item ; schema:isPartOf <https://en.wikipedia.org/> }
  OPTIONAL { ?item wdt:P31 wd:Q5 . BIND(1 AS ?human) }
}"""


def ask(query, patience=180):
    """The answer as TSV. Waits as long as the server says if it has had too many questions, up to `patience` seconds."""
    url = f"{ENDPOINT}?{urllib.parse.urlencode({'query': query, 'action': 'tsv_export'})}"
    while True:
        try:
            with urllib.request.urlopen(urllib.request.Request(url, headers={"User-Agent": AGENT}), timeout=300) as reply:
                return reply.read().decode()
        except urllib.error.HTTPError as e:
            wait = int(e.headers.get("Retry-After") or 0) + 2
            if e.code != 429 or wait > patience:
                raise
            patience -= wait
            time.sleep(wait)


def plain(term):
    """An IRI or a literal without its brackets, quotes and type."""
    if term.startswith("<") and term.endswith(">"):
        return term[1:-1]
    if term.startswith('"'):
        return term[1:term.rindex('"')]
    return term


def add(items, column, text):
    """Adds one answer to {item: {column: values}}."""
    for row in list(csv.reader(io.StringIO(text), delimiter="\t", quoting=csv.QUOTE_NONE))[1:]:
        item, id_, image, article, human = map(plain, row)
        values = items[item.rsplit("/", 1)[-1]]
        values[column].add(id_)
        if image:
            name = image.removeprefix(PICTURE).removeprefix(PICTURE.replace("http:", "https:"))
            values["commons_images"].add(urllib.parse.unquote(name).replace("_", " "))
        if article:
            values["enwiki_titles"].add(urllib.parse.unquote(article.removeprefix(ARTICLE)))
        if human:
            values["is_human"].add("1")


def lines(items):
    yield COLUMNS
    for qid in sorted(items):
        values = items[qid]
        yield (qid, *("|".join(sorted(values[c])) for c in COLUMNS[1:-1]), "1" if values["is_human"] else "0")


def main():
    if len(sys.argv) != 2:
        raise SystemExit(__doc__)
    folder = os.path.join(sys.argv[1], "wikidata")
    os.makedirs(folder, exist_ok=True)
    path = os.path.join(folder, "wikidata_music_entities_all.tsv")
    if os.path.exists(path):
        raise SystemExit(f"have {path}")
    items = defaultdict(lambda: defaultdict(set))
    for column, prop in IDS.items():
        add(items, column, ask(QUERY % prop))
    with open(path + ".part", "w") as f:
        f.writelines("\t".join(line) + "\n" for line in lines(items))
    os.replace(path + ".part", path)
    print(f"{len(items)} items in {path}")


if __name__ == "__main__":
    main()
