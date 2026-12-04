"""Writes the engine gate's inputs: the first N documents of a parquet corpus as lowercase words,
one per line, and a query file of `kind<TAB>words` lines (or, and, phrase).

    uv run --with pyarrow python scripts/gate-corpus.py <corpus.parquet> <queries.tsv> <docs> <out-dir>

The query file's lines are `id<TAB>kind<TAB>text` (open-search-bench's olap-bench format) or
`kind<TAB>text`; texts are normalized as the documents are.
"""

import re
import sys
from pathlib import Path

import pyarrow.parquet as pq

WORD = re.compile(r"[^0-9a-z]+")


def words(text: str) -> str:
    return " ".join(w for w in WORD.split(text.lower()) if w)


def main() -> None:
    src, queries, n, out = sys.argv[1], sys.argv[2], int(sys.argv[3]), Path(sys.argv[4])
    out.mkdir(parents=True, exist_ok=True)
    f = pq.ParquetFile(src)
    names = f.schema_arrow.names
    col = next((c for c in ("text", "body", "content", "passage") if c in names), None)
    if col is None:
        raise SystemExit(f"no text column among {names}")
    written = 0
    with open(out / "corpus.txt", "w") as w:
        for batch in f.iter_batches(columns=[col], batch_size=10_000):
            for t in batch.column(0).to_pylist():
                w.write(words(t or "") + "\n")
                written += 1
                if written == n:
                    break
            if written == n:
                break
    with open(queries) as q, open(out / "queries.tsv", "w") as w:
        for line in q:
            parts = line.rstrip("\n").split("\t")
            kind, text = (parts[1], parts[2]) if len(parts) == 3 else (parts[0], parts[1])
            text = words(text)
            if kind in ("or", "and", "phrase") and text:
                w.write(f"{kind}\t{text}\n")
                if kind == "and":  # the same words as a phrase: phrase latency on real text
                    w.write(f"phrase\t{text}\n")
    print(f"{written} documents in {out / 'corpus.txt'}")


main()
