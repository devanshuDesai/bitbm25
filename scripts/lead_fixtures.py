"""Asks a running Lead server for the terms of each fixture line; see lead-fixtures.sh.

Writes unicode.jsonl and whitespace.jsonl (TIN's defaults) and matrix.jsonl: for every option set
of the matrix below, each line's terms (tin.tokenize) and each distinct term's first position.
Lead's tokenize returns no positions, so a position comes from an index with those options: the
smallest k with `<term> IN FIRST k WORDS` is the term's first position + 1. A term whose query
doesn't analyze back to itself (tin.ql_parse) gets null and isn't compared.
"""
import itertools
import json
import os
import re
import sys
import time

import psycopg

url, out, image = sys.argv[1:4]
# libpq reads every PG<letter> variable, and a PGHOSTADDR or a PGSERVICE's settings would send the
# connection elsewhere: only the URL says where it goes
for k in [k for k in os.environ if re.match("PG[A-Z]", k)]:
    del os.environ[k]
# waits as pg_isready does (libpq's PQping), so a server that answers but isn't the container is
# refused below, not waited for
for _ in range(60):
    if psycopg.pq.PGconn.ping(url.encode()) == psycopg.pq.Ping.OK:
        break
    time.sleep(1)
else:
    sys.exit("Lead didn't come up")
# the URL names the database lead-fixtures.sh made for this run in its container, under a random
# name: a server that isn't that container has none (the connection fails), and a proxy answers from
# another (current_database() differs), so nothing is written there
info = psycopg.conninfo.conninfo_to_dict(url)


def refuse(why):
    sys.exit(f"the server at {info['host']}:{info['port']} isn't the container this run started ({why}): nothing was written")


try:
    conn = psycopg.connect(url, autocommit=True)
except psycopg.OperationalError as e:
    refuse(str(e).strip())
at = conn.execute("SELECT pg_catalog.current_database()").fetchone()[0]
if at != info["dbname"]:
    refuse(f"it answered from database {at}")
conn.execute("CREATE EXTENSION IF NOT EXISTS tin")
conn.execute("SET enable_seqscan = off")
with open(f"{out}/corpus.txt", encoding="utf-8", newline="\n") as f:
    lines = f.read().split("\n")[:-1]

for tokenizer in ["unicode", "whitespace"]:
    with open(f"{out}/{tokenizer}.jsonl", "w", encoding="utf-8", newline="\n") as f:
        for text in lines:
            terms = [r[0] for r in conn.execute("SELECT t FROM tin.tokenize(%s, tokenizer => %s) AS t", (text, tokenizer))]
            f.write(json.dumps({"text": text, "terms": terms, "len": len(terms)}, ensure_ascii=False) + "\n")

DEFAULT = {"tokenizer": "unicode", "long_tokens": "split", "graphemes": "emoji", "max_token_bytes": 256, "stemmer": None}
sets = []
for tok, long, graph, mtb, gaps in itertools.product(
    ["unicode", "whitespace"], ["split", "truncate", "discard"], ["emoji", "retain", "discard"], [4, 7, 256], ["preserve", "collapse"]
):
    if tok == "whitespace" and graph != "emoji":
        continue
    sets.append({**DEFAULT, "tokenizer": tok, "long_tokens": long, "graphemes": graph, "max_token_bytes": mtb, "gaps": gaps})
for stem, gaps in itertools.product(["en", "fr"], ["preserve", "collapse"]):
    sets.append({**DEFAULT, "stemmer": stem, "gaps": gaps})

ANALYSIS = ["tokenizer", "case_folding", "accent_folding", "long_tokens", "max_token_bytes", "graphemes", "position_gaps", "stemmer"]


def args(o):
    return [o["tokenizer"], "fold", "fold", o["long_tokens"], o["max_token_bytes"], o["graphemes"], o["gaps"], o["stemmer"]]


def probe_ok():
    """The position probe on a known row: `cc` of `aa bb cc dd` is first at 2."""
    conn.execute("DROP TABLE IF EXISTS probe; CREATE TABLE probe (id int, b text)")
    conn.execute("INSERT INTO probe VALUES (1, 'aa bb cc dd')")
    conn.execute("CREATE INDEX ON probe USING tin (b)")
    got = [conn.execute("SELECT count(*) FROM probe WHERE b ==> %s", (f"cc IN FIRST {k} WORDS",)).fetchone()[0] for k in (2, 3)]
    return got == [0, 1]


if not probe_ok():
    sys.exit("the IN FIRST k WORDS probe doesn't give positions")

terms_cache = {}
with open(f"{out}/matrix.jsonl", "w", encoding="utf-8", newline="\n") as f:
    for n, o in enumerate(sets):
        conn.execute("DROP TABLE IF EXISTS m; CREATE TABLE m (id int, b text)")
        with conn.cursor().copy("COPY m (id, b) FROM STDIN") as cp:
            for i, text in enumerate(lines):
                cp.write_row((i, text))
        with_ = f"tokenizer = {o['tokenizer']}, long_tokens = {o['long_tokens']}, max_token_bytes = {o['max_token_bytes']}, graphemes = {o['graphemes']}, position_gaps = {o['gaps']}"
        if o["stemmer"]:
            with_ += f", stemmer = {o['stemmer']}"
        conn.execute(f"CREATE INDEX ON m USING tin (b) WITH ({with_})")
        for i, text in enumerate(lines):
            key = (text, o["tokenizer"], o["long_tokens"], o["graphemes"], o["max_token_bytes"], o["stemmer"])
            if key not in terms_cache:
                a = args(o)
                terms_cache[key] = [
                    r[0]
                    for r in conn.execute(
                        "SELECT t FROM tin.tokenize(%s, tokenizer => %s, case_folding => %s, accent_folding => %s, long_tokens => %s,"
                        " max_token_bytes => %s, graphemes => %s, position_gaps => %s, stemmer => %s) AS t",
                        [text] + a,
                    )
                ]
            terms = terms_cache[key]
            first = {}
            for term in dict.fromkeys(terms):
                q, parsed = conn.execute(
                    "SELECT tin.maybe_quote(%s), tin.ql_parse(tin.maybe_quote(%s), false, %s, %s, %s, %s, %s, %s, %s, %s)", [term, term] + args(o)
                ).fetchone()
                if parsed not in (q, term):
                    first[term] = None
                    continue
                lo, hi = 1, 1
                hit = lambda k: conn.execute("SELECT count(*) FROM m WHERE id = %s AND b ==> %s", (i, f"{q} IN FIRST {k} WORDS")).fetchone()[0] > 0
                while not hit(hi):
                    lo, hi = hi + 1, hi * 2
                    if hi > 1 << 16:
                        sys.exit(f"no position for {term!r} in line {i}")
                while lo < hi:
                    mid = (lo + hi) // 2
                    if hit(mid):
                        hi = mid
                    else:
                        lo = mid + 1
                first[term] = hi - 1
            f.write(json.dumps({"text": text, **o, "terms": terms, "first": first}, ensure_ascii=False) + "\n")
        print(f"option set {n + 1}/{len(sets)} done", flush=True)

with open(f"{out}/SOURCE", "w") as f:
    f.write(
        f"Generated by scripts/lead-fixtures.sh from {image}; len is the term count. In matrix.jsonl, first is\n"
        "each distinct term's first position, found as the smallest k with `<term> IN FIRST k WORDS` minus 1\n"
        "(null when the term doesn't analyze back to itself as a query).\n"
    )
print(f"{len(lines)} lines x 2 tokenizers, and {len(sets)} option sets, written to {out}")
