#!/usr/bin/env python3
"""fr6-corpora.py OUT...: fixes-fr6 phase 2 step 4, the corpora of this round's new A/B cases, written
into each OUT directory (the analysis A/B reads $AB_DIR/corpus-<name>.txt, one value a line; the
CJK Postgres setup reads $FR6_CORPORA/corpus-<name>.txt with pg_read_file). Deterministic: fixed
seeds and local sources only (no download). A file already present is checked against its digest
instead of written, so every run reads the same bytes.

  fr      French: 2,000 lines of 50 words drawn from rust-stemmers' French test vocabulary (NFC,
          accented), the English corpus's shape; C1's accent fold, stemmer and stopword filter.
  vi      Vietnamese-like: 2,000 lines of 60 syllables generated from Vietnamese initials, nuclei,
          tone marks and finals, with commas and periods (NFC). No Vietnamese text is on the drive,
          so the syllables are generated, not prose.
  vinfd   vi in NFD: every tone and vowel mark a combining mark after its base letter, so C1's
          normalizer reads runs of marks.
  zh      Chinese prose: ferrous-opencc's bench text (the Zuo zhuan, simplified script), one
          non-empty line a value.
  zhlong  the same text joined into 16 values of about 64 KiB (cut at a 。).
  jalong  Japanese generated from IPADIC's lexicon (mecab-ipadic in Lindera's build cache): clauses
          of a common noun and a particle, a verb's base form, 。 or 、 between; 16 values of about
          64 KiB.
  kolong  Korean generated from ko-dic's lexicon (mecab-ko-dic in Lindera's build cache): eojeols
          of a common noun and a particle, a verb stem with 다, period and space; 16 values of
          about 64 KiB.
"""
import hashlib, os, random, sys, tarfile, unicodedata

R = os.environ.get('AB_REGISTRY') or os.path.join(os.environ['CARGO_HOME'], 'registry/src/index.crates.io-1949cf8c6b5b557f')
CACHE = '/Volumes/ExternalData/XDG/lindera-cache-an/6.2.0-fmt2'
LONG, VALUES = 64 << 10, 16


def lexicon(tar, enc, files, col_pos=None, want=None, limit=3000):
    """surface forms of the `limit` cheapest rows (MeCab cost, column 3) of the files named"""
    t = tarfile.open(os.path.join(CACHE, tar))
    rows = []
    for m in t.getmembers():
        if os.path.basename(m.name) in files:
            for l in t.extractfile(m).read().decode(enc).splitlines():
                f = l.split(',')
                if len(f) > 4 and f[0] and (want is None or want(f)):
                    rows.append((int(f[3]), f[0]))
    rows.sort()
    seen, out = set(), []
    for _, s in rows:
        if s not in seen:
            seen.add(s)
            out.append(s)
        if len(out) == limit:
            break
    return out


def longs(sentence, seed):
    r = random.Random(seed)
    vals = []
    for _ in range(VALUES):
        v = []
        n = 0
        while n < LONG:
            s = sentence(r)
            v.append(s)
            n += len(s.encode())
        vals.append(''.join(v).strip())
    return vals


def fr():
    r = random.Random(61)
    words = open(f'{R}/rust-stemmers-1.2.0/test_data/voc_fr.txt', encoding='utf-8').read().split()
    return [unicodedata.normalize('NFC', ' '.join(r.choice(words) for _ in range(50))) for _ in range(2000)]


def vi():
    r = random.Random(62)
    initials = 'b c ch d đ g gh gi h k kh l m n ng ngh nh p ph qu r s t th tr v x'.split() + ['']
    nuclei = 'a ă â e ê i o ô ơ u ư y ia iê ua uô ưa ươ oa oe uy'.split()
    finals = ['', '', 'c', 'ch', 'm', 'n', 'ng', 'nh', 'p', 't', 'i', 'o', 'u', 'y']
    tones = ['', '\u0300', '\u0301', '\u0309', '\u0303', '\u0323']  # grave, acute, hook, tilde, dot below

    def syllable():
        n = r.choice(nuclei)
        t = r.choice(tones)
        # the tone mark on the nucleus's last vowel when a final follows, else its first
        f = r.choice(finals)
        i = len(n) - 1 if f or len(n) == 1 else 0
        return unicodedata.normalize('NFC', r.choice(initials) + n[:i + 1] + t + n[i + 1:] + f)

    lines = []
    for _ in range(2000):
        out = []
        for k in range(60):
            s = syllable()
            if k % 12 == 0:
                s = s[:1].upper() + s[1:]
            out.append(s + ('.' if k % 12 == 11 else ',' if k % 5 == 4 else ''))
        lines.append(' '.join(out))
    return lines


def zh_text():
    return [l.strip() for l in open(f'{R}/ferrous-opencc-0.4.0/benches/data/zuozhuan.txt', encoding='utf-8') if l.strip()]


def zhlong():
    text = ''.join(zh_text())
    vals, i = [], 0
    for _ in range(VALUES):
        j = i + LONG // 3  # 3 bytes a character
        j = text.find('。', j) + 1 or len(text)
        vals.append(text[i:j])
        i = j % len(text)
    return vals


def jalong():
    nouns = lexicon('mecab-ipadic-2.7.0-20250920.tar.gz', 'utf-8', {'Noun.csv'})
    verbs = lexicon('mecab-ipadic-2.7.0-20250920.tar.gz', 'utf-8', {'Verb.csv'}, want=lambda f: f[9] == '基本形')
    particles = 'は が を に で と の も へ から まで'.split()

    def sentence(r):
        k = r.randint(2, 5)
        return ''.join(r.choice(nouns) + r.choice(particles) + ('、' if r.random() < 0.3 else '') for _ in range(k)) + r.choice(verbs) + '。'
    return longs(sentence, 63)


def kolong():
    tar = 'mecab-ko-dic-2.1.1-20180720.tar.gz'
    nouns = lexicon(tar, 'utf-8', {'NNG.csv'})
    verbs = lexicon(tar, 'utf-8', {'VV.csv'})
    particles = '이 가 을 를 은 는 도 에 에서 로 와 과 의'.split()

    def sentence(r):
        k = r.randint(3, 8)
        return ' '.join(r.choice(nouns) + r.choice(particles) for _ in range(k)) + ' ' + r.choice(verbs) + '다. '
    return longs(sentence, 64)


CORPORA = {
    'fr': fr, 'vi': vi, 'vinfd': lambda: [unicodedata.normalize('NFD', l) for l in vi()],
    'zh': zh_text, 'zhlong': zhlong,
}

for out in sys.argv[1:]:
    os.makedirs(out, exist_ok=True)
    for name, make in CORPORA.items():
        data = ''.join(l + '\n' for l in make()).encode()
        path = os.path.join(out, f'corpus-{name}.txt')
        digest = hashlib.sha256(data).hexdigest()[:16]
        if os.path.exists(path):
            old = hashlib.sha256(open(path, 'rb').read()).hexdigest()[:16]
            if old != digest:
                sys.exit(f'{path}: digest {old}, generated {digest}: not the same corpus')
        else:
            with open(path + '.tmp', 'wb') as f:
                f.write(data)
            os.replace(path + '.tmp', path)
        rows = data.split(b'\n')[:-1]
        print(f'{path}: {len(rows)} lines, {len(data)} bytes, longest {max(map(len, rows))}, sha256 {digest}')
