#!/bin/sh
# Builds the release artifact twice, each time from nothing and in another
# directory, prints both digests and fails when they differ.
# usage: reproduce.sh TARGET
set -eu
target=${1:?usage: reproduce.sh TARGET}
root=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$root/target"
work=$(mktemp -d "$root/target/reproduce.XXXXXX")
trap 'rm -rf "$work"' EXIT
trap 'exit 130' HUP INT TERM

build() {
    artifact=$(sh "$root/deploy/build.sh" "$target" "$root/Cargo.toml" boundsdb-cli "$work/$1")
    digest=$(sha256sum <"$artifact")
    echo "${digest%% *}"
}
first=$(build first)
echo "$first  first build, $target"
second=$(build second-and-longer)
echo "$second  second build, $target"
[ "$first" = "$second" ] || {
    echo "reproduce.sh: the two builds differ" >&2
    exit 1
}
