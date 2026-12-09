"""Writes the engine gate's query files from a corpus's own words: q-or.tsv, q-and.tsv and
q-phrase.tsv (`kind<TAB>words`, the same texts in each), q-empty.tsv (empty, for the open-only run)
and queries.tsv (all three).

    python3 -I bench/det/gate-queries.py <corpus.txt> <titles.txt> <docs> <count> <out-dir>

Of <count> texts, two thirds are titles of 2 or 3 words and one third 2 or 3 consecutive words of
an article's body, all from the first <docs> lines (titles.txt is wiki-corpus.py's, in the same
order), drawn with a fixed seed. A phrase text matches at least the article it came from.
"""

import random
import sys
from pathlib import Path


def main() -> None:
    corpus, titles, docs, count, out = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4]), Path(sys.argv[5])
    out.mkdir(parents=True, exist_ok=True)
    rng = random.Random(7)
    with open(titles) as f:
        names = [t.split() for _, t in zip(range(docs), f)]
    candidates = sorted({" ".join(t) for t in names if 2 <= len(t) <= 3})
    from_titles = rng.sample(candidates, count * 2 // 3)
    want = sorted(rng.sample(range(min(docs, len(names))), count - len(from_titles)))
    from_bodies = []
    with open(corpus) as f:
        at = iter(want)
        nxt = next(at, None)
        for i, line in enumerate(f):
            if nxt is None:
                break
            if i == nxt:
                ws = line.split()[len(names[i]) :]  # the body: the title's words come first
                n = rng.choice((2, 3))
                if len(ws) >= n:
                    s = rng.randrange(len(ws) - n + 1)
                    from_bodies.append(" ".join(ws[s : s + n]))
                nxt = next(at, None)
    texts = from_titles + from_bodies
    rng.shuffle(texts)
    files = {k: open(out / f"q-{k}.tsv", "w") for k in ("or", "and", "phrase")}
    with open(out / "queries.tsv", "w") as every:
        for k, f in files.items():
            for t in texts:
                f.write(f"{k}\t{t}\n")
                every.write(f"{k}\t{t}\n")
            f.close()
    (out / "q-empty.tsv").write_text("")
    print(f"{len(texts)} texts ({len(from_titles)} titles, {len(from_bodies)} body n-grams) in {out}")


main()
