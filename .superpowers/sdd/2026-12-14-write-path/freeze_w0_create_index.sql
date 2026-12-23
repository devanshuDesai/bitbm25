\set ON_ERROR_STOP on
-- Task 0's 10,000-row CREATE INDEX fixture (serial build; 1MB maintenance_work_mem cuts several files)
CREATE EXTENSION IF NOT EXISTS pg_bitbm25;
DROP TABLE IF EXISTS w0_build;
CREATE TABLE w0_build (id int, body text);
INSERT INTO w0_build
SELECT g, array_to_string(ARRAY(SELECT 'w' || ((g * 7919 + k * 104729) % 5000) FROM generate_series(1, 40) k ORDER BY k), ' ')
FROM generate_series(1, 10000) g ORDER BY g;
SET max_parallel_maintenance_workers = 0;
SET bitbm25.build_summary_min_duration = 0;
SELECT pg_backend_pid() AS pid, 'small' AS run;
SET maintenance_work_mem = '1MB';
CREATE INDEX w0_build_idx ON w0_build USING bitbm25 (body) WITH (tokenizer = 'whitespace');
SELECT (bitbm25.index_info('w0_build_idx'::regclass)->'segments') AS segments_small;
DROP INDEX w0_build_idx;
SELECT 'default' AS run;
RESET maintenance_work_mem;
SHOW maintenance_work_mem;
CREATE INDEX w0_build_idx ON w0_build USING bitbm25 (body) WITH (tokenizer = 'whitespace');
SELECT (bitbm25.index_info('w0_build_idx'::regclass)->'segments') AS segments_default;
