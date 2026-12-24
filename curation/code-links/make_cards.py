#!/usr/bin/env python3
"""Write cards for reading: one per MusicBrainz album, with each Discogs entry to judge it against, side by side.

  make_cards.py code_links_to_read.tsv OUT_DIR [--psql psql] [--chars 85000] [--shuffle SEED] [--first 1] [--whole]

Reads the mirror through psql (PGHOST and so on), read-only. Writes OUT_DIR/cards-001.txt and so on, each small enough for one reader, and
OUT_DIR/key.tsv, which ties each answer (card number and letter) to the line of the input it is about. Give every reader RUBRIC.md and one file.
"""
import argparse, csv, glob, io, os, random, re, subprocess, unicodedata
from collections import Counter, defaultdict

PER_CARD = 5  # entries on one card; an album with more gets another card
CROWDED = {"head": 5, "tail": 1, "extra": 3}  # how much of a track list a card shows if it has many entries
WHOLE = {"head": 1_000_000}
NO_TITLE = re.compile(r"\W*(untitled|unknown|track|side|part|chapter|kapitel|teil)?\W*(\d*|[ivx]+|[a-d])\W*$", re.I)


def fetch(psql, sql):
    """Rows of a query, NULL as ''."""
    p = subprocess.run([psql, "-X", "-q", "-v", "ON_ERROR_STOP=1", "-f", "-"], input=f"COPY ({sql}) TO STDOUT (FORMAT csv);",
                       capture_output=True, text=True)
    if p.returncode:
        raise SystemExit(p.stderr.strip()[-600:])
    csv.field_size_limit(1 << 30)
    return list(csv.reader(io.StringIO(p.stdout)))


def array(ids):
    return "'{" + ",".join(sorted(set(map(str, ids)))) + "}'"


def norm(s):
    s = unicodedata.normalize("NFKD", s.replace("&", "and")).casefold()
    return re.sub(r"[^\w]|_", "", "".join(c for c in s if not unicodedata.combining(c)))


def forms(title):
    """A title's normalised forms: whole and either side of "A = B", then the same without words in brackets."""
    whole = {norm(t) for t in [title, *title.split(" = ")]}
    bare = {norm(re.sub(r"[(\[][^)\]]*[)\]]", "", t)) for t in [title, *title.split(" = ")]}
    return whole - {""}, bare - {""}


def marks(mb_rows, rows):
    """Marks the rows whose title MusicBrainz has too, each used once: * the same title, ~ the same but for words in brackets."""
    out, used = {}, set()
    for sign, form in (("*", 0), ("~", 1)):
        at = defaultdict(list)
        for i, (title, _, heading) in enumerate(rows):
            if i not in out and not heading and not NO_TITLE.match(title):
                for k in forms(title)[form]:
                    at[k].append(i)
        for m, (title, _, _) in enumerate(mb_rows):
            free = {i for k in forms(title)[form] for i in at[k] if i not in out}
            if m not in used and free:
                used.add(m)
                out[min(free, key=lambda i: abs(i - m))] = sign
    return out


def clock(seconds):
    return f"{seconds // 60}:{seconds % 60:02d}" if seconds else ""


def track_list(rows, marked={}, head=9, tail=3, extra=6):
    """Rows (title, seconds, is_heading). A long list keeps its ends and up to `extra` marked rows between them."""
    if not rows:
        return "(no track list)"
    n = len(rows)
    show = set(range(n)) if n <= head + tail + 3 else set(range(head)) | set(range(n - tail, n)) | set(
        [i for i in sorted(marked) if head <= i < n - tail][:extra])
    out, last = [], -1
    for i in sorted(show):
        if i > last + 1:
            out.append(f"(card cut: {i - last - 1} more rows)")
        title, sec, heading = rows[i]
        title = title[:60] or "(blank)"
        out.append(f"{marked.get(i, '')}{'[heading: ' + title + ']' if heading else title} {clock(sec)}".strip())
        last = i
    return " | ".join(out)


def size(rows):
    """How many tracks, and the running time as far as it is known."""
    tracks, headings = [s for _, s, h in rows if not h], [s for _, s, h in rows if h and s]
    timed = [s for s in tracks if s]
    if timed:
        time = clock(sum(timed)) + ("" if len(timed) == len(tracks) else f" for only {len(timed)} of them")
    else:
        time = f"{clock(sum(headings))} by {len(headings)} timed headings" if headings else "no lengths"
    return f"{len(tracks)} tracks, {time}"


def fit(mb_rows, rows):
    """How much of the longer track list is on the other side too, by title."""
    longer = max(sum(not heading for *_, heading in side) for side in (mb_rows, rows))
    return len(marks(mb_rows, rows)) / longer if longer else 0


def is_alone(link):
    """Whether the card is about one release, and not about the other editions of its master."""
    return link["entry"].startswith("dr:")


def closest(data, link):
    """The two editions of an album and an entry that fit best, unless those on the card fit well or about as well."""
    tracks, mb, dc = data["tracks"], link["mb_release"], link["dc_release"]
    ours = fit(tracks[mb], tracks[dc])
    if ours >= 0.8:
        return None
    versions = [dc] if is_alone(link) else data["versions"].get(dc, [dc])
    best, *pair = max((fit(tracks[g], tracks[i]), g, i) for g in data["releases"][mb] for i in versions)
    return pair if best > ours + 0.1 else None


def tally(data, release, room=400):
    """The other releases of this one's album or entry by title and number of tracks, the most frequent first, and how many of each there are.
    What does not fit in `room` characters is counted."""
    group, own = data["filed"].get(release, (None, None))
    others = data["groups"].get(group, Counter()) - Counter([own])
    left, out = others.total(), []
    for (title, tracks), n in sorted(others.items(), key=lambda g: (-g[1], g[0])):
        text = f"{title[:60]} ({tracks})" + (f" ×{n}" if n > 1 else "")
        if out and sum(map(len, out)) + len(text) > room:
            return "; ".join(out) + f"; and {left} more, under other titles or with other numbers of tracks"
        out.append(text)
        left -= n
    return "; ".join(out)


def load(psql, links):
    data = defaultdict(dict)
    rel, dr = {x["mb_release"] for x in links}, {x["dc_release"] for x in links}
    for g, others in fetch(psql, f"""
        SELECT r.gid, string_agg(o.gid::text, ' ') FROM mb.release r JOIN mb.release o ON o.release_group = r.release_group
        WHERE r.gid = ANY({array(rel)}::uuid[]) GROUP BY r.gid"""):
        data["releases"][g] = others.split()
    for i, others in fetch(psql, f"""
        SELECT d.id, string_agg(o.id::text, ' ') FROM discogs.release d JOIN discogs.release o ON o.master_id = d.master_id
        WHERE d.id = ANY({array(dr)}::int[]) AND d.master_id > 0 GROUP BY d.id"""):
        data["versions"][i] = others.split()
    rel, dr = rel.union(*data["releases"].values()), dr.union(*data["versions"].values())
    R, D = f"ANY({array(rel)}::uuid[])", f"ANY({array(dr)}::int[])"
    for g, *row in fetch(psql, f"""
        SELECT r.gid, r.name, ac.name, rg.name, gc.name, coalesce(t.name, ''), coalesce(r.barcode, ''), coalesce(r.comment, ''),
               coalesce(rg.comment, ''),
               (SELECT string_agg(concat_ws(' ', l.name, rl.catalog_number), '; ') FROM mb.release_label rl LEFT JOIN mb.label l ON l.id = rl.label
                WHERE rl.release = r.id),
               (SELECT string_agg(concat_ws(' ', f.name, m.track_count), ' + ' ORDER BY m.position) FROM mb.medium m
                LEFT JOIN mb.medium_format f ON f.id = m.format WHERE m.release = r.id),
               (SELECT string_agg(DISTINCT a.name, ' / ') FROM mb.artist_credit_name n JOIN mb.artist_alias a ON a.artist = n.artist
                WHERE n.artist_credit = r.artist_credit AND n.artist <> 1 AND a.name <> n.name),
               coalesce((SELECT min(date_year) FROM mb.release_country c WHERE c.release = r.id),
                        (SELECT min(date_year) FROM mb.release_unknown_country c WHERE c.release = r.id)),
               least((SELECT min(date_year) FROM mb.release o JOIN mb.release_country c ON c.release = o.id
                      WHERE o.release_group = rg.id AND o.status IS DISTINCT FROM 6),
                     (SELECT min(date_year) FROM mb.release o JOIN mb.release_unknown_country c ON c.release = o.id
                      WHERE o.release_group = rg.id AND o.status IS DISTINCT FROM 6)),
               rg.gid
        FROM mb.release r JOIN mb.artist_credit ac ON ac.id = r.artist_credit JOIN mb.release_group rg ON rg.id = r.release_group
        JOIN mb.artist_credit gc ON gc.id = rg.artist_credit LEFT JOIN mb.release_group_primary_type t ON t.id = rg.type
        WHERE r.gid = {R}"""):
        data["mb"][g] = row
    for i, *row in fetch(psql, f"""
        SELECT d.id, d.title, array_to_string(d.artist_names, ', '), d.released, d.country, array_to_string(d.styles, ', '), m.title,
               array_to_string(m.artist_names, ', '), m.year,
               (SELECT string_agg(DISTINCT concat_ws(' ', l.label_name, l.catno), '; ') FROM discogs.release_label l WHERE l.release_id = d.id),
               (SELECT string_agg(DISTINCT value, '; ') FROM discogs.release_identifier b WHERE b.release_id = d.id AND b.id_type = 'Barcode'),
               (SELECT count(*) FROM discogs.release e WHERE e.master_id = m.id), d.master_id
        FROM discogs.release d LEFT JOIN discogs.master m ON m.id = d.master_id WHERE d.id = {D}"""):
        data["dc"][i] = row
    data["groups"] = defaultdict(Counter)
    for release, group, title, n in fetch(psql, f"""
        SELECT r.gid::text, 'm' || r.release_group, r.name, (SELECT coalesce(sum(m.track_count), 0) FROM mb.medium m WHERE m.release = r.id)
        FROM mb.release r WHERE r.gid = {R}
        UNION ALL SELECT d.id::text, 'd' || d.master_id, d.title,
            (SELECT count(*) FROM discogs.release_track t WHERE t.release_id = d.id AND btrim(coalesce(t.position, '')) <> '')
        FROM discogs.release d WHERE d.id = {D} AND d.master_id > 0"""):
        data["filed"][release] = group, (title, int(n))
        data["groups"][group][title, int(n)] += 1
    tracks = defaultdict(list)
    for g, title, ms in fetch(psql, f"""
        SELECT r.gid, t.name, coalesce(t.length, 0) FROM mb.release r JOIN mb.medium m ON m.release = r.id JOIN mb.track t ON t.medium = m.id
        WHERE r.gid = {R} AND NOT t.is_data_track ORDER BY r.id, m.position, t.position"""):
        tracks[g].append((title, round(int(ms) / 1000), False))
    for i, title, sec, heading in fetch(psql, f"""
        SELECT release_id, coalesce(title, ''), coalesce(duration_s, 0), btrim(coalesce(position, '')) = ''
        FROM discogs.release_track WHERE release_id = {D} ORDER BY release_id, seq"""):
        tracks[i].append((title, int(sec), heading == "t"))
    data["tracks"] = tracks
    return data


def mb_side(data, gid, whole):
    name, artist, rg, rg_artist, kind, barcode, note, rg_note, labels, formats, alias, year, first, _ = data["mb"][gid]
    head = f"{artist} — {name}" + (f" (album: {rg_artist} — {rg})" if (rg, rg_artist) != (name, artist) else "")
    rows = data["tracks"][gid]
    text = f"MB | {head} | {kind or 'type?'} | {year or first or 'year?'} | {formats or 'format?'} | {labels or 'no label'} | barcode {barcode or '-'}"
    text += "".join(f" | note: {x}" for x in (note, rg_note) if x)
    if alias:
        text += f"\n   also known as: {alias[:200]}"
    if others := tally(data, gid):
        text += f"\n   the album's other releases (tracks): {others}"
    return text + f"\n   {size(rows)}: {track_list(rows, **WHOLE if whole else {})}"


def dc_side(data, letter, link, crowded, whole):
    title, artist, date, country, styles, m_title, m_artist, m_year, labels, barcodes, editions, _ = data["dc"][link["dc_release"]]
    rows, mb_rows = data["tracks"][link["dc_release"]], data["tracks"][link["mb_release"]]
    text = f"{letter} | {artist} — {title} | {date or 'year?'} {country} | {labels or 'no label'} | {styles or '-'} | barcode {barcodes[:60] or '-'}"
    if m_title and (m_title, m_artist) != (title, artist) and not is_alone(link):
        text += f" | one of {editions} editions of: {m_artist} — {m_title}, {m_year or 'year?'}"
    if not is_alone(link) and (others := tally(data, link["dc_release"])):
        text += f"\n   other editions (tracks): {others}"
    marked = marks(mb_rows, rows)
    note = size(rows)
    if mb_rows and rows:
        same = sum(m == "*" for m in marked.values())
        note += f", {same} of MB's {len(mb_rows)} titles are here (*)"
        note += f" and {len(marked) - same} with other words in brackets (~)" if len(marked) > same else ""
    limits = WHOLE if whole else CROWDED if crowded else {}
    return text + f"\n   {note}: {track_list(rows, marked, **limits)}"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("links")
    ap.add_argument("out")
    ap.add_argument("--psql", default="psql")
    ap.add_argument("--chars", type=int, default=85_000, help="size of one reader's file")
    ap.add_argument("--shuffle", type=int, metavar="SEED")
    ap.add_argument("--first", type=int, default=1, help="number of the first card")
    ap.add_argument("--whole", action="store_true", help="show every track, however long the lists are")
    a = ap.parse_args()
    with open(a.links, newline="") as f:
        links = list(csv.DictReader(f, delimiter="\t", quoting=csv.QUOTE_NONE))
    if not links:
        raise SystemExit("nothing to read")
    if glob.glob(os.path.join(a.out, "*")) or glob.glob(os.path.join(a.out, os.pardir, "*", "*.tsv")):
        raise SystemExit(f"{a.out} is not new: answers belong to the cards they were given")
    data = load(a.psql, links)
    albums = defaultdict(list)
    for x in links:
        mb, dc = data["mb"].get(x["mb_release"]), data["dc"].get(x["dc_release"])
        if not mb or not dc or x["rg_gid"] != mb[-1] or x["entry"] not in (f"dm:{dc[-1]}", f"dr:{x['dc_release']}"):
            raise SystemExit(f"{x['rg_gid']} {x['entry']} is not what the mirror has now: list again")
        albums[x["rg_gid"]].append(x)
    groups = [v[i:i + PER_CARD] for _, v in sorted(albums.items()) for i in range(0, len(v), PER_CARD)]
    if a.shuffle is not None:
        random.Random(a.shuffle).shuffle(groups)
    os.makedirs(a.out, exist_ok=True)
    files, size = [[]], 0
    with open(os.path.join(a.out, "key.tsv"), "w") as key:
        key.write("answer\t" + "\t".join(links[0]) + "\n")
        for number, group in enumerate(groups, a.first):
            lines, seen = [f"#{number}"], None
            for letter, x in zip("ABCDE", group):
                if x["mb_release"] != seen:
                    seen = x["mb_release"]
                    lines.append(mb_side(data, seen, a.whole))
                lines.append(dc_side(data, letter, x, len(group) > 2, a.whole))
                if other := closest(data, x):
                    lines.append(f"{letter}, the same album and entry in the two editions that fit best:")
                    lines.append(mb_side(data, other[0], a.whole) if other[0] != seen else "MB | as above")
                    seen = other[0]
                    lines.append(dc_side(data, letter, dict(x, mb_release=other[0], dc_release=other[1]), True, a.whole))
                key.write(f"{number}{letter}\t" + "\t".join(x.values()) + "\n")
            card = "\n".join(lines).replace("\r", " ") + "\n"
            if size + len(card) > a.chars and files[-1]:
                files.append([])
                size = 0
            files[-1].append(card)
            size += len(card)
    for i, cards in enumerate(files, 1):
        with open(os.path.join(a.out, f"cards-{i:03d}.txt"), "w") as f:
            f.write("\n".join(cards))
    print(f"{len(groups)} cards, {len(links)} entries, {len(files)} files")


if __name__ == "__main__":
    main()
