# fixes-fr6 C2, phase 2: JIEBA_PREFIX_WORDS (heap_bound.rs) for jieba-rs 0.10.3's dictionary.
# A position's DAG edges are the dictionary words that are prefixes of the text there; the most
# over every text is the most dictionary words that are prefixes of one dictionary word (the
# longest match at a position is itself a word). Prints that count, the word, and its prefixes:
# that word repeated is the adversarial input for `packaged_heap_within_their_charge`.
# Usage: nice -n 19 python3 -I jiebastats.py <jieba-rs-0.10.3>/src/data/dict.txt
import sys
words = set()
for line in open(sys.argv[1], encoding='utf-8'):
    f = line.split()
    if f:
        words.add(f[0])
best = (0, None)
for w in words:
    n = sum(1 for k in range(1, len(w) + 1) if w[:k] in words)
    if n > best[0]:
        best = (n, w)
print('words', len(words))
print('JIEBA_PREFIX_WORDS =', best[0], 'at', repr(best[1]), [best[1][:k] for k in range(1, len(best[1]) + 1) if best[1][:k] in words])
print('longest word bytes', max(len(w.encode()) for w in words))
print('ASCII words', sum(1 for w in words if w.isascii()))
