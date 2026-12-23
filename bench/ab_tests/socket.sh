#!/bin/sh
# fixes-fr8 item 9: a Postgres run's servers, which trust every connection, are reached only through
# a Unix socket in a directory of the user's alone: they listen on no TCP port, and every psql and
# pg_isready goes to that directory, removed at exit. The stand-in psql records the host it is
# given and that directory's mode; the setup asks the server itself.
T=socket
. "$(dirname "$0")/common.sh"
c1=e1f98c7 c2=8c2905c
: "${PG_CONFIG:=/Volumes/ExternalData/XDG/pgrx-wp/18.7/pgrx-install/bin/pg_config}"
export PG_CONFIG
real=$("$PG_CONFIG" --bindir)
mkdir "$WORK/pgbin"
for tool in initdb pg_ctl; do
	printf '#!/bin/sh\nexec %s/%s "$@"\n' "$real" "$tool" >"$WORK/pgbin/$tool"
done
for tool in psql pg_isready; do
	cat >"$WORK/pgbin/$tool" <<EOS
#!/bin/sh
host= prev=
for a; do [ "\$prev" != -h ] || host=\$a; prev=\$a; done
echo "$tool \$host \$(/bin/ls -ld "\$host" 2>/dev/null | cut -c1-10)" >>"$WORK/hosts"
exec $real/$tool "\$@"
EOS
done
cat >"$WORK/pg_config" <<EOS
#!/bin/sh
if [ "\$1" = --bindir ]; then echo "$WORK/pgbin"; else exec "$PG_CONFIG" "\$@"; fi
EOS
chmod +x "$WORK"/pgbin/* "$WORK/pg_config"
cat >"$WORK/setup.sql" <<'EOF'
DO $$ BEGIN
	IF current_setting('listen_addresses') <> '' OR inet_server_port() IS NOT NULL THEN
		RAISE EXCEPTION 'the server listens on TCP: listen_addresses %, port %', current_setting('listen_addresses'), inet_server_port();
	END IF;
END $$
