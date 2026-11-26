# Postgres's own test tools for what one backend can't test: `make installcheck` runs the isolation
# specs in specs/ against a running server (`cargo pgrx start`), and the TAP tests in t/, which make
# their own clusters. Build and install the extension first with `cargo pgrx install`.
PG_CONFIG ?= pg_config
ISOLATION = $(basename $(notdir $(wildcard specs/*.spec)))
ISOLATION_OPTS = --load-extension=injection_points --load-extension=pg_bitbm25
TAP_TESTS = 1
PGXS := $(shell $(PG_CONFIG) --pgxs)
include $(PGXS)
