"""Writes a gate corpus from English Wikipedia XML dump parts: one article per line, title words
first, lowercased, with every run of characters outside [0-9a-z] as one space (as
scripts/gate-corpus.py normalizes), in dump order. Main-namespace pages only, redirects skipped.
Also writes the titles, normalized the same way, one per line in the same order (for queries).

    python3 -I bench/det/wiki-corpus.py <out-dir> <part.xml.bz2>...

The stand-in for the laptop's gate corpus (see docs/cloud-pilot.md): two parts of the
enwiki-20261201 dump, pages-articles17.xml-p20570393p22070392 and -p22070393p23570392, from
https://dumps.wikimedia.org/enwiki/20261201/. Markup is stripped with regular expressions
(templates, tables, references, tags, comments, file and category links); what is left over is
punctuation, which normalization removes.
"""

import bz2
import html
import multiprocessing
import re
import sys
import xml.etree.ElementTree as ET
from pathlib import Path

WORD = re.compile(r"[^0-9a-z]+")
COMMENT = re.compile(r"<!--.*?-->", re.S)
REF = re.compile(r"<ref[^>/]*/>|<ref[^>]*>.*?</ref>", re.S | re.I)
DROP_BLOCK = re.compile(r"<(gallery|math|chem|score|syntaxhighlight|source|timeline|graph|mapframe)[^>]*>.*?</\1>", re.S | re.I)
TAG = re.compile(r"<[^<>]{0,500}>")
INNER_LINK = re.compile(r"\[\[([^\[\]|]*)(?:\|([^\[\]]*))?\]\]")
EXT_LINK = re.compile(r"\[(?:https?:)?//[^\s\]]*\s*([^\]]*)\]")
NAMESPACE = re.compile(r"^\s*:?\s*(file|image|category|media|wikt|wiktionary|[a-z]{2,3}(-[a-z]+)?)\s*:", re.I)


def drop_nested(text: str, open_: str, close: str) -> str:
    """Removes every outermost open_ ... close span, counting nesting."""
    if open_ not in text:
        return text
    tokens = re.compile(re.escape(open_) + "|" + re.escape(close))
    out, depth, start = [], 0, 0
    for m in tokens.finditer(text):
        if m.group() == open_:
            if depth == 0:
                out.append(text[start : m.start()])
            depth += 1
        elif depth > 0:
            depth -= 1
            if depth == 0:
                start = m.end()
                out.append(" ")
    if depth == 0:
        out.append(text[start:])
    return "".join(out)


def link(m: re.Match) -> str:
    target, label = m.group(1), m.group(2)
    if NAMESPACE.match(target):
        return " "
    return " " + (label if label is not None else target) + " "


def plain(text: str) -> str:
    text = COMMENT.sub(" ", text)
    text = REF.sub(" ", text)
    text = DROP_BLOCK.sub(" ", text)
    text = drop_nested(text, "{{", "}}")
    text = drop_nested(text, "{|", "|}")
    for _ in range(4):  # innermost links first: a file's caption may hold links
        text, n = INNER_LINK.subn(link, text)
        if n == 0:
            break
    text = EXT_LINK.sub(r" \1 ", text)
    text = html.unescape(text)
    text = TAG.sub(" ", text)
    return text


def words(text: str) -> str:
    return " ".join(w for w in WORD.split(text.lower()) if w)


def one_part(args: tuple[str, str]) -> tuple[str, int]:
    src, out = args
    n = 0
    with bz2.open(src, "rb") as f, open(out + ".corpus", "w") as c, open(out + ".titles", "w") as t:
        ns = title = redirect = None
        for event, el in ET.iterparse(f, events=("end",)):
            tag = el.tag.rsplit("}", 1)[-1]
            if tag == "title":
                title = el.text or ""
            elif tag == "ns":
                ns = el.text
            elif tag == "redirect":
                redirect = True
            elif tag == "text":
                if ns == "0" and not redirect:
                    body = words(plain(el.text or ""))
                    if body:
                        head = words(title)
                        c.write(f"{head} {body}\n" if head else f"{body}\n")
                        t.write(head + "\n")
                        n += 1
                el.clear()
            elif tag == "page":
                ns = title = redirect = None
                el.clear()
    return out, n


def main() -> None:
    out_dir, parts = Path(sys.argv[1]), sys.argv[2:]
    out_dir.mkdir(parents=True, exist_ok=True)
    jobs = [(p, str(out_dir / f"part{i}")) for i, p in enumerate(parts)]
    with multiprocessing.Pool(len(jobs)) as pool:
        done = pool.map(one_part, jobs)
    total = 0
    with open(out_dir / "corpus.txt", "w") as c, open(out_dir / "titles.txt", "w") as t:
        for out, n in done:
            c.write(Path(out + ".corpus").read_text())
            t.write(Path(out + ".titles").read_text())
            Path(out + ".corpus").unlink()
            Path(out + ".titles").unlink()
            total += n
    print(f"{total} articles in {out_dir / 'corpus.txt'}")


if __name__ == "__main__":
    main()
