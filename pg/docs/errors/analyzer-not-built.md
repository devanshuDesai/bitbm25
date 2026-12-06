# analyzer-not-built

## Message

the <tokenizer> tokenizer is not in this build: build with the cargo feature <feature>, or use a package that has it

## SQLSTATE

0A000

## Causes

The index names a tokenizer (or `chinese_convert`) whose data is a cargo feature this build of
pg_bitbm25 lacks: `icu`, `jieba`, `chinese-convert`, `lindera-ja`, `lindera-ko` or `lindera-zh`.
It is raised at `CREATE INDEX`, and when an index built by another build is opened.

## Diagnose

The DETAIL names the tokenizer and the feature. Release packages have every feature but
`lindera-zh` (CC-CEDICT is CC BY-SA 4.0, so it stays opt-in).

## Fix

Install a pg_bitbm25 built with that feature (`cargo pgrx install --features <feature>`), or
choose another tokenizer.

## Example

```
ERROR:  the jieba tokenizer is not in this build: build with the cargo feature jieba, or use a package that has it
DETAIL:  tokenizer = jieba, feature = jieba
HINT:  Install a pg_bitbm25 built with the cargo feature jieba (release packages have every analysis feature but lindera-zh), or choose another tokenizer.  See bitbm25 error analyzer-not-built.
```
