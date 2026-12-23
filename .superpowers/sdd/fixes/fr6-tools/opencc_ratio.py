# fixes-fr6 M2, phase 2: the most each convert= mode can lengthen a text, from every entry of every
# OpenCC map it applies, as exact fractions.
#
# What the runtime applies (opencc-jieba-rs 9dd99ec, src/opencc.rs): `OpenCC::convert(text, mode,
# false)` runs the mode's rounds in order (`s2t` .. `tw2sp`, `convert_rounds`), each round
# `phrases_cut_convert_cow` over the previous round's output with that round's maps; punctuation
# conversion is off (`false`), and the compat-ideograph, Unicode-compat and detofu tables run only
# from their own public methods, never from `convert`. A round cuts its input at delimiters
# (`split_string_ranges`, inclusive, covering it), cuts each range with Jieba (`cut_words`: the
# default cut, a partition), and writes each word as: the word itself (a one-character
# delimiter); the value of one map entry whose key is the whole word; or, for a word no key
# matches, left to right, the value of the longest key that is a prefix of the rest (FMM, words of
# 3+ characters) or of the character's own key (`convert_by_char`), else the character copied.
# Every output byte is therefore either a copied input character or the value of an entry whose
# key is exactly the input bytes it replaces, so one round makes at most
# max(1, max over its maps' entries of value bytes / key bytes) times its input (an empty key is
# never looked up: every lookup is of a word or character). A mode's growth is the product over
# its rounds.
#
# The dictionary the runtime loads is `Dictionary::new()`: src/dictionary_lib/dicts/
# dictionary.json.zst, embedded with include_bytes! and decoded by the crate's vendored Zstandard
# decoder. This tool decodes that same file with the zstd CLI and scans every entry of it,
# duplicates included (serde keeps the last; the scan takes the most over all), reports whether
# the uncompressed dictionary.json beside it is byte-identical (the Rust test reads that one), and
# whether the upstream dicts/*.txt (the pack's source, through `from_dicts`) hold the same entries.
#
# Usage: nice -n 19 python3 -I opencc_ratio.py <opencc-jieba-rs checkout>
import hashlib, json, os, subprocess, sys
from fractions import Fraction

crate = sys.argv[1]
dicts = os.path.join(crate, 'src', 'dictionary_lib', 'dicts')
packed = open(os.path.join(dicts, 'dictionary.json.zst'), 'rb').read()
decoded = subprocess.run(['zstd', '-dc', os.path.join(dicts, 'dictionary.json.zst')], check=True, capture_output=True).stdout
plain = open(os.path.join(dicts, 'dictionary.json'), 'rb').read()
sha = lambda b: hashlib.sha256(b).hexdigest()
print('crate', os.path.basename(os.path.normpath(crate)))
print('dictionary.json.zst', len(packed), 'bytes, sha256', sha(packed))
print('decoded (zstd -dc)  ', len(decoded), 'bytes, sha256', sha(decoded))
print('dictionary.json     ', len(plain), 'bytes, sha256', sha(plain))
print('decoded pack byte-identical to dictionary.json:', decoded == plain)

# every object as its list of pairs, so a duplicated key is seen
def load(raw):
    top = json.loads(raw.decode('utf-8'), object_pairs_hook=lambda pairs: pairs)
    return dict(top)['schema_version'], {name: [kv for k, kv in body if k == 'map'][0] for name, body in top if isinstance(body, list)}

version, maps = load(decoded)
plain_version, plain_maps = load(plain)
print('schema_version', version)
# the Rust test (analysis::cjk) reads dictionary.json: the same maps, entry for entry
same_maps = version == plain_version and maps.keys() == plain_maps.keys() and all(sorted(maps[m]) == sorted(plain_maps[m]) for m in maps)
print('decoded pack and dictionary.json hold the same maps and entries:', same_maps)

# the upstream text files, in `Dictionary::from_dicts`' order, read as `load_dictionary_from_path`
# reads them: trim the line's end, skip blank and # lines and a leading BOM, key TAB values, the
# first whitespace-separated value, skip an empty key or value; a later line for a key replaces it
txt = {'st_characters': 'STCharacters', 'st_phrases': 'STPhrases', 'ts_characters': 'TSCharacters', 'ts_phrases': 'TSPhrases',
       'tw_phrases': 'TWPhrases', 'tw_phrases_rev': 'TWPhrasesRev', 'hk_phrases': 'HKPhrases', 'hk_phrases_rev': 'HKPhrasesRev',
       'tw_variants_phrases': 'TWVariantsPhrases', 'tw_variants': 'TWVariants', 'tw_variants_rev': 'TWVariantsRev',
       'tw_variants_rev_phrases': 'TWVariantsRevPhrases', 'hk_variants_phrases': 'HKVariantsPhrases', 'hk_variants': 'HKVariants',
       'hk_variants_rev': 'HKVariantsRev', 'hk_variants_rev_phrases': 'HKVariantsRevPhrases', 'jps_characters': 'JPShinjitaiCharacters',
       'jps_characters_rev': 'JPShinjitaiCharactersRev', 'jps_phrases': 'JPShinjitaiPhrases'}

def read_txt(path):
    d, seen = {}, False
    for line in open(path, encoding='utf-8'):
        s = line.rstrip()
        if not s or s.lstrip().startswith('#'):
            continue
        if not seen:
            s, seen = s.lstrip('\ufeff'), True
            if not s:
                continue
        if '\t' not in s:
            continue
        k, v = s.split('\t', 1)
        v = (v.split() or [''])[0]
        if k and v:
            d[k] = v
    return d

def ratio(k, v):
    return Fraction(len(v.encode()), len(k.encode()))

worst = {}
print()
print('per map: entries, empty keys, duplicated keys, same entries as dicts/<file>.txt, worst entry (value bytes / key bytes)')
for name in sorted(maps):
    pairs = maps[name]
    empty = sum(1 for k, _ in pairs if not k)
    dup = len(pairs) - len({k for k, _ in pairs})
    src = os.path.join(crate, 'dicts', txt.get(name, '-') + '.txt')
    same = (read_txt(src) == dict(pairs)) if name in txt and os.path.exists(src) else 'no source file'
    scored = sorted(((ratio(k, v), k, v) for k, v in pairs if k), key=lambda t: (-t[0], t[1]))
    if scored:
        r, k, v = scored[0]
        worst[name] = (r, k, v)
        over = sum(1 for t in scored if t[0] > 1)
        print(f'{name}: {len(pairs)} entries, {empty} empty, {dup} duplicated, same as txt: {same}; worst {r} = {len(v.encode())}/{len(k.encode())} at {k!r} -> {v!r}; {over} entries above 1')
        for r2, k2, v2 in scored[1:4]:
            print(f'    next {r2} = {len(v2.encode())}/{len(k2.encode())} at {k2!r} -> {v2!r}')
    else:
        worst[name] = None
        print(f'{name}: {len(pairs)} entries, {empty} empty, {dup} duplicated, same as txt: {same}; no entries')

# each mode's rounds, in order (src/opencc.rs `s2t` .. `tw2sp`), each round's maps
ST = ('ST', ['st_phrases', 'st_characters'])
TS = ('TS', ['ts_phrases', 'ts_characters'])
TW_VARIANTS = ('TW_VARIANTS', ['tw_variants_phrases', 'tw_variants'])
TW_PHRASES_VARIANTS = ('TW_PHRASES_VARIANTS', ['tw_phrases', 'tw_variants_phrases', 'tw_variants'])
TW_VARIANTS_REV = ('TW_VARIANTS_REV', ['tw_variants_rev', 'tw_variants_rev_phrases'])
TW_PHRASES_REV = ('TW_PHRASES_REV', ['tw_phrases_rev'])
modes = {'t2s': [TS], 's2t': [ST], 'tw2s': [TW_VARIANTS_REV, TS], 'tw2sp': [TW_VARIANTS_REV, TW_PHRASES_REV, TS],
         's2tw': [ST, TW_VARIANTS], 's2twp': [ST, TW_PHRASES_VARIANTS]}

def round_growth(maps_of):
    best = (Fraction(1), None, None, None)  # an unmatched character is copied: 1
    for m in maps_of:
        w = worst[m]
        if w and w[0] > best[0]:
            best = (w[0], m, w[1], w[2])
    return best

print()
print('per round: max(1, worst over its maps)')
for label, ms in [ST, TS, TW_VARIANTS, TW_PHRASES_VARIANTS, TW_VARIANTS_REV, TW_PHRASES_REV]:
    g, m, k, v = round_growth(ms)
    at = f'{m} {k!r} -> {v!r}' if m else 'no entry above 1'
    print(f'round {label} {ms}: {g.numerator}/{g.denominator} ({float(g):.4f}), at {at}')

print()
print('per mode: the product over its rounds, exact')
for mode, rounds in modes.items():
    p = Fraction(1)
    for _, ms in rounds:
        p *= round_growth(ms)[0]
    print(f'mode {mode}: rounds {[l for l, _ in rounds]}: {p.numerator}/{p.denominator} ({float(p):.4f})')
