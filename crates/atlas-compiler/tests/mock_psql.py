#!/usr/bin/env python3
"""Stands in for psql: prints the rows of the first rule whose text is in the query.

The rules are in the file `psql.json` beside the link this is started by."""

import json
import pathlib
import sys

rules = json.loads(pathlib.Path(sys.argv[0]).with_name("psql.json").read_text())
sys.stdout.write(next((rows for text, rows in rules if text in sys.argv[-1]), ""))
