import sys, csv, io, collections
path, enc_name = sys.argv[1], sys.argv[2]   # extracted dictionary source directory, schema: ipadic|kodic|cedict
import os
members = {n: None for n in os.listdir(path)}
def read(name):
    return open(os.path.join(path, name), encoding='utf-8').read()
# char.def
cats = {}       # name -> (invoke, group, length)
order = []
ranges = []
for line in read('char.def').splitlines():
    line = line.split('#')[0].strip()
    if not line: continue
    f = line.split()
    if line.startswith('0x'):
        b = f[0].split('..')
        lo = int(b[0],16); hi = int(b[1],16) if len(b)==2 else lo
        ranges.append((lo, hi, f[1:]))
        for c in f[1:]:
            if c not in order: order.append(c)
    else:
        cats[f[0]] = tuple(int(x) for x in f[1:4])
        if f[0] not in order: order.append(f[0])
# unk.def, as lindera-dictionary 6.2's `parse_unk` reads it: each line split at commas, its first
# field the category name, matched exactly
unk = collections.Counter()
for line in read('unk.def').splitlines():
    unk[line.split(',')[0]] += 1
print('categories (invoke,group,length), unk entries:')
for c in cats: print('  ', c, cats[c], unk[c])
# per BMP codepoint category list (lindera: union over matching ranges in file order, DEFAULT if none)
maxcats = 0; combos = collections.Counter(); maxU = 0; maxU_combo=None
bounds = sorted({0, 0x10000} | {lo for lo,hi,cs in ranges} | {hi+1 for lo,hi,cs in ranges})
for a, b in zip(bounds, bounds[1:]):
    cp = a
    cl = []
    for lo, hi, cs in ranges:
        if lo <= cp <= hi:
            for c in cs:
                if c not in cl: cl.append(c)
    if not cl: cl = ['DEFAULT']
    t = tuple(cl); combos[t] += b - a
    U = sum(unk[c] * ((cats[c][2] + 1) if cats[c][2] > 0 else 1) for c in cl)
    if U > maxU: maxU, maxU_combo = U, t
    maxcats = max(maxcats, len(cl))
# past the BMP: char.def's ranges are UCS-2 (lindera's `parse_hex_codepoint`), so every such
# character takes the row past the last range, DEFAULT
U = unk['DEFAULT'] * ((cats['DEFAULT'][2] + 1) if cats['DEFAULT'][2] > 0 else 1)
combos[('DEFAULT',)] += 0x110000 - 0x10000
if U > maxU: maxU, maxU_combo = U, ('DEFAULT',)
print('max categories per char', maxcats)
print('category combos:', dict(combos))
print('U_max (unknown edges started at one position, upper bound) =', maxU, 'for', maxU_combo)
# lexicon
count = collections.Counter(); maxcols = 0; mincols = 99
reading_idx = {'ipadic': 11, 'kodic': 7}.get(enc_name, 10**9)  # CC-CEDICT: no reading form
best_ratio = (0, None); max_read = (0, None); sum_rows = 0
for name in members:
    if not name.endswith('.csv') or '/' in name: continue
    for row in csv.reader(io.StringIO(read(name))):
        if not row: continue
        surf = row[0].strip()
        if not surf: continue
        try:
            int(row[1]); int(row[2]); int(row[3])
        except Exception:
            continue
        if enc_name == 'ipadic':
            surf = surf.replace('\u2015', '\u2014').replace('\uff5e', '\u301c')
        count[surf] += 1; sum_rows += 1
        maxcols = max(maxcols, len(row)); mincols = min(mincols, len(row))
        if len(row) > reading_idx:
            # the field as lindera stores it (`write_words_files`: untrimmed, `normalize`d under
            # IPADIC, which keeps every byte length) and its reading-form filters test it
            r = row[reading_idx]
            if r != '*':
                rb, sb = len(r.encode()), len(surf.encode())
                if rb / sb > best_ratio[0]: best_ratio = (rb / sb, (surf, r))
                if rb > max_read[0]: max_read = (rb, (surf, r))
print('rows', sum_rows, 'surfaces', len(count), 'cols min/max', mincols, maxcols)
# a token's details (lindera 6.2 token.rs `ensure_details`): Vec::with_capacity(max(its fields,
# the schema's custom field count)), its fields the row's columns past the four Lindera reads,
# known rows and unk.def rows alike; the schema's count is the lindera-<dict> crate's
# metadata.json `dictionary_schema.fields` less 4 (ipadic 13, ko-dic 12: the lexicon's columns)
unkcols = max((len(l.split(',')) for l in read('unk.def').splitlines() if l.strip()), default=0)
print('details (fields past 4, known and unk.def rows) =', max(maxcols, unkcols) - 4, '; known cols max', maxcols, 'unk.def cols max', unkcols)
most = max(count.values())  # once: taken per surface, the line was quadratic (hours on IPADIC)
print('max entries per surface', most, [s for s,c in count.items() if c == most][:3])
print('max surface chars', max(len(s) for s in count), 'max surface bytes', max(len(s.encode()) for s in count))
best = (0, None)
for s in count:
    tot = 0
    for k in range(1, len(s)+1):
        tot += count.get(s[:k], 0)
    if tot > best[0]: best = (tot, s)
print('P_max (dictionary edges started at one position) =', best[0], 'at surface', repr(best[1]), [ (best[1][:k], count.get(best[1][:k],0)) for k in range(1,len(best[1])+1) if count.get(best[1][:k],0)])
# max number of distinct match lengths at one position
bestl = (0, None)
for s in count:
    n = sum(1 for k in range(1, len(s)+1) if s[:k] in count)
    if n > bestl[0]: bestl = (n, s)
print('max distinct prefix-match lengths at one position', bestl)
print('reading bytes / surface bytes max', best_ratio, 'max reading bytes', max_read)
# The most lattice edges a sentence's text starts, per byte of it (heap_bound's
# `LinderaDict::edges`). The edges that start at a position whose character is c are the
# dictionary words that are prefixes of the text there, at most P(c), the most dictionary
# entries that are prefixes of one surface starting with c (the longest match is a surface and
# every match is its prefix), and the unknown-word candidates of c's categories, U(c), as U_max
# counts them; c takes len(c) bytes of the text, so a sentence of B bytes starts at most
# B max_c (P(c) + U(c)) / len(c) edges. Characters that start no surface count U(c) alone, at the
# shortest character of their category row.
from fractions import Fraction
def cats_of(cp):
    if cp >= 0x10000:
        return ['DEFAULT']
    cl = []
    for lo, hi, cs in ranges:
        if lo <= cp <= hi:
            for c in cs:
                if c not in cl: cl.append(c)
    return cl or ['DEFAULT']
def u_of(cl):
    return sum(unk[c] * ((cats[c][2] + 1) if cats[c][2] > 0 else 1) for c in cl)
def utf8len(cp):
    return 1 if cp < 0x80 else 2 if cp < 0x800 else 3 if cp < 0x10000 else 4
first = {}  # first character -> (P(c), the surface reaching it)
for s in count:
    tot = sum(count.get(s[:k], 0) for k in range(1, len(s) + 1))
    if tot > first.get(s[0], (0, None))[0]:
        first[s[0]] = (tot, s)
per = (Fraction(0), None)
for c, (p, s) in first.items():
    u = u_of(cats_of(ord(c)))
    e = Fraction(p + u, utf8len(ord(c)))
    if e > per[0]:
        per = (e, 'char %r (%d bytes): P %d at surface %r, U %d' % (c, utf8len(ord(c)), p, s, u))
for a in bounds[:-1] + [0x10000]:
    u = u_of(cats_of(a))
    e = Fraction(u, utf8len(a))
    if e > per[0]:
        per = (e, 'no surface, row at U+%04X (%d bytes): U %d' % (a, utf8len(a), u))
print('edges per byte (max over characters c of (P(c) + U(c)) / len(c)) = %d/%d (%.3f) at %s' % (per[0].numerator, per[0].denominator, float(per[0]), per[1]))
