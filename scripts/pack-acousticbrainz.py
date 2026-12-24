#!/usr/bin/env python3
"""Pack the three archives of AcousticBrainz's last dump into the one file a build reads.

  scripts/pack-acousticbrainz.py INPUTS_DIR

Reads INPUTS_DIR/ab/acousticbrainz-lowlevel-features-20220623-{rhythm,tonal,lowlevel}.tar.zst, through `zstd` and `tar`, and writes
INPUTS_DIR/ab/ab_core_rows_27b.bin.zst. The dump is finished, so this is done once. It holds all recordings in memory.

Each recording has 27 bytes, sorted by its MBID: the MBID (16), tempo * 10 (u16), key and scale (u8), loudness * 100 (i16), dynamic complexity,
danceability and onset rate * 100 (u16 each). They are those of its first submission. Missing is the highest value, or for loudness the lowest.
"""
import math, multiprocessing, os, struct, subprocess, sys

DUMP = "acousticbrainz-lowlevel-features-20220623"
KEYS = {"C": 0, "C#": 1, "Db": 1, "D": 2, "D#": 3, "Eb": 3, "E": 4, "F": 5, "F#": 6, "Gb": 6, "G": 7, "G#": 8, "Ab": 8, "A": 9, "A#": 10, "Bb": 10, "B": 11}
SCALES = {"major": 0, "minor": 1}
ROW = struct.Struct("<16sHBhHHH")
NONE = 65535
NO_KEY = 255
NO_LOUDNESS = -32768


def number(text, scale, low=0, high=65534, missing=NONE):
    try:
        x = float(text)
    except ValueError:
        return missing
    return min(max(round(x * scale), low), high) if math.isfinite(x) else missing


def key(name, scale):
    return KEYS[name] << 2 | SCALES.get(scale, 2) if name in KEYS else NO_KEY


# For each archive: its columns, and what is kept of them.
KINDS = {
    "rhythm": (("bpm", "danceability", "onset_rate"), lambda b, d, o: (number(b, 10), number(d, 100), number(o, 100))),
    "tonal": (("key_key", "key_scale"), lambda k, s: (key(k, s),)),
    "lowlevel": (("average_loudness", "dynamic_complexity"), lambda l, c: (number(l, 100, -32767, 32767, NO_LOUDNESS), number(c, 100))),
}


def lines(path):
    """The lines of the one CSV in a .tar.zst."""
    unpack = subprocess.Popen(["zstd", "-dc", path], stdout=subprocess.PIPE)
    untar = subprocess.Popen(["tar", "-xOf", "-"], stdin=unpack.stdout, stdout=subprocess.PIPE, text=True, errors="replace")
    unpack.stdout.close()
    yield from (line.rstrip("\r\n") for line in untar.stdout)
    failed = [untar.wait(), unpack.wait()]
    if any(failed):
        raise RuntimeError(f"{path} could not be read to its end")  # a pool never reports a SystemExit


def first_submissions(rows, kind):
    """{MBID: values} from the lines of a CSV. The submission with offset 0 counts, or the first there is."""
    columns, values = KINDS[kind]
    head = next(rows).split(",")
    mbid, offset, *at = (head.index(c) for c in ("mbid", "submission_offset", *columns))
    out = {}
    for row in rows:
        cells = row.split(",")
        if len(cells) <= max(mbid, offset, *at):
            continue
        try:
            recording = bytes.fromhex(cells[mbid].replace("-", ""))
        except ValueError:
            continue
        if len(recording) == 16 and (recording not in out or cells[offset] == "0"):
            out[recording] = values(*(cells[i] for i in at))
    return out


def pack(rhythm, tonal, lowlevel):
    """The rows of all recordings, in order."""
    for recording in sorted(rhythm.keys() | tonal.keys() | lowlevel.keys()):
        tempo, danceability, onsets = rhythm.get(recording, (NONE,) * 3)
        loudness, complexity = lowlevel.get(recording, (NO_LOUDNESS, NONE))
        yield ROW.pack(recording, tempo, *tonal.get(recording, (NO_KEY,)), loudness, complexity, danceability, onsets)


def read(job):
    folder, kind = job
    return first_submissions(lines(os.path.join(folder, f"{DUMP}-{kind}.tar.zst")), kind)


def main():
    if len(sys.argv) != 2:
        raise SystemExit(__doc__)
    folder = os.path.join(sys.argv[1], "ab")
    path = os.path.join(folder, "ab_core_rows_27b.bin.zst")
    with multiprocessing.Pool(len(KINDS)) as pool:
        kinds = pool.map(read, [(folder, kind) for kind in KINDS])
    squeeze = subprocess.Popen(["zstd", "-19", "-T0", "-q", "-f", "-o", path + ".part"], stdin=subprocess.PIPE)
    n = 0
    for n, row in enumerate(pack(*kinds), 1):
        squeeze.stdin.write(row)
    squeeze.stdin.close()
    if squeeze.wait():
        raise SystemExit("zstd failed")
    os.replace(path + ".part", path)
    print(f"{n} recordings in {path}")


if __name__ == "__main__":
    main()
