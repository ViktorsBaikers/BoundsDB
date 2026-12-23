#!/bin/sh
# Builds the release artifact and runs the sample journey in a root that holds
# only that file and an empty directory, without network, before and after a
# restart. Needs bwrap.
# usage: clean-host.sh [TARGET]
set -eu
target=${1:-x86_64-unknown-linux-gnu}
root=$(cd "$(dirname "$0")/.." && pwd)
sql=$root/fixtures/cli/journey.sql
artifact=$(sh "$root/deploy/build.sh" "$target")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
trap 'exit 130' HUP INT TERM
mkdir "$work/data"

# Every call is a new process in new namespaces: no library, no /dev or /proc.
host() {
    bwrap --unshare-all --die-with-parent --clearenv \
        --ro-bind "$artifact" /boundsdb --bind "$work/data" /data /boundsdb "$@"
}
compare() {
    host compare /data/db --table usage --baseline '2 * units' \
        --candidate "CASE class WHEN 'L' THEN 1 WHEN 'M' THEN 2 ELSE 6 END * units"
}

{
    host init /data/db
    host sql /data/db <"$sql"
    compare
    # After the restart, the reads alone.
    grep '^SELECT' "$sql" | host sql /data/db
    compare
} >"$work/found"

# Identities differ from run to run; everything else is fixed.
sed 's/"@[a-z0-9]*"/"@"/g' "$root/fixtures/cli/journey.jsonl" >"$work/expected"
sed 's/"[0-9a-f]\{32\}"/"@"/g' "$work/found" >"$work/named"
diff "$work/expected" "$work/named" >&2 || {
    echo "clean-host.sh: the journey differs from fixtures/cli/journey.jsonl" >&2
    exit 1
}
digest=$(sha256sum <"$artifact")
echo "clean-host.sh: $target ${digest%% *}: three classes, revision 2 and difference 500, before and after restart"
