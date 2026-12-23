#!/usr/bin/env python3
"""Scan icu_segmenter_data's baked files for the facts the ICU4X word-segmenter heap bound uses.

Usage: python3 -I icu_heap_scan.py <icu_segmenter_data-X.Y.Z/data>

Prints, and asserts:
- each LSTM model's name, ModelType, dic length and matrix dims (data bytes == 4 * product(dims));
- hunits (fw_u dims[1]) per model;
- the word rules' complex_property and the code points carrying it: the lowest one and the
  fewest UTF-8 bytes of any such character.
"""
import re
import sys


def rust_bytes(lit):
    out = bytearray()
    i = 0
    while i < len(lit):
        c = lit[i]
        if c == '\\':
            n = lit[i + 1]
            if n == 'x':
                out.append(int(lit[i + 2:i + 4], 16))
                i += 4
                continue
            out.append({'0': 0, 'n': 10, 'r': 13, 't': 9, '\\': 92, '"': 34, "'": 39}[n])
            i += 2
            continue
        out.append(ord(c))
        i += 1
    return bytes(out)


def lstm_models(path):
    t = open(path, encoding='latin-1').read()
    trie = re.search(r'store: b"((?:[^"\\]|\\.)*)"', t).group(1)
    starts = [m.start() for m in re.finditer(r'ModelType::(\w+)', t)] + [len(t)]
    kinds = re.findall(r'ModelType::(\w+)', t)
    fields = ['embedding', 'fw_w', 'fw_u', 'fw_b', 'bw_w', 'bw_u', 'bw_b', 'time_w', 'time_b']
    models = []
    for k in range(len(kinds)):
        seg = t[starts[k]:starts[k + 1]]
        dic = rust_bytes(re.search(r'VarZeroVec16::from_bytes_unchecked\(b"((?:[^"\\]|\\.)*)"\)', seg).group(1))
        mats = re.findall(r'LstmMatrix(\d)::from_parts_unchecked\(\s*\[([^\]]*)\]\s*,\s*unsafe\s*\{\s*zerovec::ZeroVec::from_bytes_unchecked\(b"((?:[^"\\]|\\.)*)"\)', seg)
        dims = {}
        for f, (_, d, lit) in zip(fields, mats):
            ds = [int(x.strip().rstrip('u16')) for x in d.split(',')]
            p = 1
            for x in ds:
                p *= x
            assert len(rust_bytes(lit)) == 4 * p, (k, f)
            dims[f] = ds
        assert len(dims) == len(fields), k
        models.append((kinds[k], dic[0] | dic[1] << 8, dims))
    return trie, models


def load_trie(path):
    t = open(path, encoding='latin-1').read()
    hm = re.search(r'CodePointTrieHeader \{ high_start: (\d+)u32, .*?trie_type: icu::collections::codepointtrie::TrieType::(\w+) \}', t)
    lits = re.findall(r'from_bytes_unchecked\(b"((?:[^"\\]|\\.)*)"\)', t[hm.end():hm.end() + 200000])
    idx, data = rust_bytes(lits[0]), rust_bytes(lits[1])
    index = [idx[i] | idx[i + 1] << 8 for i in range(0, len(idx), 2)]
    complex_property = int(re.search(r'complex_property: (\d+)u8', t).group(1))
    assert hm.group(2) == 'Small'
    return int(hm.group(1)), index, data, complex_property


def get(trie, cp):
    # icu_collections 2.3 codepointtrie/cptrie.rs: get32, fast_index, internal_small_index (Small type)
    high_start, index, data, _ = trie
    if cp <= 0xFFF:
        return data[index[cp >> 6] + (cp & 63)]
    if cp >= high_start:
        return data[len(data) - 2]
    i1v = index[(cp >> 14) + (0x1000 >> 6)]
    i3b = index[i1v + ((cp >> 9) & 31)]
    i3p = (cp >> 4) & 31
    if i3b & 0x8000 == 0:
        db = index[i3b + i3p]
    else:
        i3b = (i3b & 0x7fff) + ((i3p & ~7) + (i3p >> 3))
        i3p &= 7
        db = (index[i3b] << (2 + 2 * i3p)) & 0x30000
        db |= index[i3b + 1 + i3p]
    return data[db + (cp & 15)]


def main(d):
    trie, models = lstm_models(d + '/segmenter_lstm_auto_v1.rs.data')
    print('LSTM trie:', trie)
    for kind, dic, dims in models:
        hunits = dims['fw_u'][1]
        assert dims['embedding'][0] == dic + 1
        print(f'{kind} dic={dic} hunits={hunits} embedding={dims["embedding"]} b={dims["fw_b"]} time_w={dims["time_w"]}')
    print('max hunits:', max(m[2]['fw_u'][1] for m in models), 'grapheme models:', sum(m[0] != 'Codepoints' for m in models))
    w = load_trie(d + '/segmenter_break_word_v1.rs.data')
    cps = [cp for cp in range(0x110000) if not 0xD800 <= cp < 0xE000 and get(w, cp) == w[3]]
    print('word complex_property', w[3], 'code points', len(cps), 'lowest', hex(min(cps)),
          'fewest UTF-8 bytes', min(len(chr(c).encode()) for c in cps))


if __name__ == '__main__':
    main(sys.argv[1])
