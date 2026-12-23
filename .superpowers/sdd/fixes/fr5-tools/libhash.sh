#!/bin/sh
# libhash.sh LIB...: fixes-fr5b step 2, the kept libraries compared: for each, the sha256 (first 16
# hex digits) of the whole file, of `otool -t` (the __TEXT,__text bytes; the two header lines are
# dropped, since the first names the file), of __TEXT,__cstring and of __TEXT,__const, and the
# size of __text
for f in "$@"; do
	w=$(shasum -a 256 "$f" | cut -c1-16)
	t=$(otool -t "$f" | tail -n +3 | shasum -a 256 | cut -c1-16)
	c=$(otool -s __TEXT __cstring "$f" | tail -n +3 | shasum -a 256 | cut -c1-16)
	k=$(otool -s __TEXT __const "$f" | tail -n +3 | shasum -a 256 | cut -c1-16)
	n=$(size -m "$f" | awk '/Section __text:/ { print $3; exit }')
	echo "$(basename "$f"): file $w; __text $t ($n bytes); __cstring $c; __TEXT,__const $k"
done
