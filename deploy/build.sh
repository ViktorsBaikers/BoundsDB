#!/bin/sh
# Builds the static release artifact and, beside it, the record the audit reads:
# cargo's build messages, the digest of every source that cargo's dep-info names
# and the digest of the file they describe.
# usage: build.sh TARGET [MANIFEST PACKAGE TARGET_DIR [CARGO_ARGS...]]
set -eu
usage='usage: build.sh TARGET [MANIFEST PACKAGE TARGET_DIR [CARGO_ARGS...]]'
target=${1:?$usage}
root=$(cd "$(dirname "$0")/.." && pwd)
manifest=${2:-$root/Cargo.toml}
package=${3:-boundsdb-cli}
out=${4:-$root/target}
if [ $# -gt 4 ]; then shift 4; else set --; fi
case $target in
x86_64-unknown-linux-gnu | aarch64-unknown-linux-musl) ;;
*) echo "build.sh: unsupported release target: $target" >&2 && exit 2 ;;
esac
rustc=${RUSTC:-rustc}
sysroot=$("$rustc" --print sysroot)
version=$("$rustc" -vV)
commit=$(printf '%s\n' "$version" | sed -n 's/^commit-hash: //p')
[ -n "$sysroot" ] && [ -n "$commit" ] ||
    { echo "build.sh: $rustc names no sysroot or commit hash" >&2 && exit 1; }
# With rust-src installed, rustc names the library sources by their real path.
remap=--remap-path-prefix=$sysroot/lib/rustlib/src/rust=/rustc/$commit
# The encoded form overrides RUSTFLAGS and every rustflags setting of a config file.
CARGO_ENCODED_RUSTFLAGS=$(printf '%s\037%s' -Ctarget-feature=+crt-static "$remap")
export CARGO_ENCODED_RUSTFLAGS
# No record of an earlier build may outlive a failed one, and a record must name
# the sources compiled now: cargo alone trusts time stamps, so neither the target
# units nor the host units (proc macros) of an earlier build are reused.
CARGO_BUILD_BUILD_DIR=$out
export CARGO_BUILD_BUILD_DIR
rm -rf "${out:?}/$target/release" "${out:?}/release"
# A source touched after this may not be what was compiled: a later modification
# time, or a later change time when the old one was kept. Not found: a directory
# that is swapped by rename while its files keep their times.
stamp=$(mktemp)
trap 'rm -f "$stamp"' EXIT
messages=$(cargo build --locked --offline --release --manifest-path "$manifest" -p "$package" \
    --bins --target "$target" --target-dir "$out" \
    --message-format=json-render-diagnostics "$@")
artifacts=$(printf '%s\n' "$messages" | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p')
[ -n "$artifacts" ] || { echo "build.sh: $package built no executable" >&2 && exit 1; }
space=$(printf '\001')
printf '%s\n' "$artifacts" | while IFS= read -r artifact; do
    # Not the sysroot alone: that of a system toolchain is /usr, which libc names too.
    if LC_ALL=C grep -qaF -e "$sysroot/lib/rustlib" "$artifact"; then
        echo "build.sh: $artifact names a directory of this machine: $sysroot/lib/rustlib" >&2
        exit 1
    fi
    # Dep-info is `artifact: source source`, with a space in a name as `\ `.
    sources=$(sed "s/\\\\ /$space/g;s/^[^ ]*: //" "$artifact.d")
    sources=$(printf '%s\n' "$sources" | tr ' \001' '\n ')
    {
        printf '%s\n' "$messages"
        printf '%s\n' "$sources" | while IFS= read -r source; do
            [ -n "$source" ] || continue
            digest=$(sha256sum <"$source")
            printf 'source %s %s\n' "${digest%% *}" "$source"
        done
        digest=$(sha256sum <"$artifact")
        printf 'sha256 %s\n' "${digest%% *}"
    } >"$artifact.build.json.new"
    # After the digests, so that a source replaced while they are taken is found.
    printf '%s\n' "$sources" | while IFS= read -r source; do
        [ -n "$source" ] || continue
        changed=$(find -H "$source" \( -newer "$stamp" -o -newercm "$stamp" \))
        if [ -n "$changed" ]; then
            echo "build.sh: changed during the build: $source" >&2
            exit 1
        fi
    done
    mv "$artifact.build.json.new" "$artifact.build.json"
    printf '%s\n' "$artifact"
done
