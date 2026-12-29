# The postgres image with the pg_winnow release package for its Postgres version and the target
# architecture: packaging/build.sh's output (packaging/out/<pg>-<arch>), built in the same
# postgres image, whose PGDG paths and libc it shares. From the repository root:
#
#   docker buildx build --platform linux/arm64 --build-arg PG=18 -f packaging/docker/Dockerfile .
#
# CREATE EXTENSION pg_winnow needs nothing else: no preload, no settings.
ARG PG=18
FROM postgres:${PG}
ARG PG
ARG TARGETARCH
COPY packaging/out/${PG}-${TARGETARCH}/ /
