-- bench/pg_ab setup for fixes-fr6 phase 2 step 4 (a) and (c), with fr6-ab-cjk-cases.txt, run by
-- fr6-tools/fr6-ab-pgrel.sh (a package with the release tokenizers and lindera-zh). The corpora are
-- fr6-tools/fr6-corpora.py's, read from $FR6_CORPORA (exported by fr6-env.sh) with pg_read_file,
-- one value a line.
\getenv corpora FR6_CORPORA
-- hz: Chinese prose, a line of the Zuo zhuan a row (5,364 rows, simplified script), in an index that
-- converts t2s (OpenCC) before chinese_compatible tokenizes
CREATE TABLE hz AS SELECT id::int, body FROM regexp_split_to_table(rtrim(pg_read_file(:'corpora' || '/corpus-zh.txt'), E'\n'), E'\n') WITH ORDINALITY AS t(body, id);
CREATE INDEX hz_idx ON hz USING bitbm25 (body) WITH (tokenizer = 'chinese_compatible', chinese_convert = 't2s');
-- hzs: the same rows in no index, for the s2twp highlight (a call's options must match an indexed
-- field's, so the other mode highlights a column no index holds)
CREATE TABLE hzs AS SELECT id, body FROM hz;
-- hlj, hlk, hlz: 16 values of about 64 KiB each, Japanese and Korean generated from IPADIC's and
-- ko-dic's words, Chinese from the Zuo zhuan, each in an index of its Lindera tokenizer (the cases
-- rebuild them)
CREATE TABLE hlj AS SELECT id::int, body FROM regexp_split_to_table(rtrim(pg_read_file(:'corpora' || '/corpus-jalong.txt'), E'\n'), E'\n') WITH ORDINALITY AS t(body, id);
CREATE TABLE hlk AS SELECT id::int, body FROM regexp_split_to_table(rtrim(pg_read_file(:'corpora' || '/corpus-kolong.txt'), E'\n'), E'\n') WITH ORDINALITY AS t(body, id);
CREATE TABLE hlz AS SELECT id::int, body FROM regexp_split_to_table(rtrim(pg_read_file(:'corpora' || '/corpus-zhlong.txt'), E'\n'), E'\n') WITH ORDINALITY AS t(body, id);
CREATE INDEX hlj_idx ON hlj USING bitbm25 (body) WITH (tokenizer = 'lindera_ja');
CREATE INDEX hlk_idx ON hlk USING bitbm25 (body) WITH (tokenizer = 'lindera_ko');
CREATE INDEX hlz_idx ON hlz USING bitbm25 (body) WITH (tokenizer = 'lindera_zh');
-- settled before the rounds, so no autovacuum changes a table or index while they run
VACUUM ANALYZE;
