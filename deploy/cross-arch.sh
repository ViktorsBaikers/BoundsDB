#!/bin/sh
# Builds both release files and checks that a store written on either processor
# type answers with the same bytes on both; arm64 runs under a user-mode emulator.
# usage: cross-arch.sh
set -eu
x86_target=x86_64-unknown-linux-gnu
arm_target=aarch64-unknown-linux-musl
root=$(cd "$(dirname "$0")/.." && pwd)
sql=$root/fixtures/cli/journey.sql
golden=$root/fixtures/format/v1

missing() {
    echo "cross-arch.sh: $1" >&2
    exit 2
}
qemu=$(command -v "${QEMU_AARCH64:-}") && [ -f "$qemu" ] && [ -x "$qemu" ] ||
    missing "set QEMU_AARCH64 to a user-mode arm64 emulator (qemu-aarch64)"
[ -n "${CARGO_HOME:-${HOME:-}}" ] || missing "set HOME or CARGO_HOME"
libdir=$("${RUSTC:-rustc}" --print target-libdir --target "$arm_target") ||
    missing "rustc cannot be run: ${RUSTC:-rustc}"
ls "$libdir"/libstd-*.rlib >/dev/null 2>&1 ||
    missing "target $arm_target is not installed: no standard library in $libdir"
[ -n "${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER:-}" ] ||
    missing "set CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER (rust-lld) to link $arm_target"
command -v readelf >/dev/null || missing "readelf (binutils) is not in PATH"

mkdir -p "$root/target"
work=$(mktemp -d "$root/target/cross-arch.XXXXXX")
# The background builds ignore an interrupt: wait for them before their directory goes.
trap 'trap "" HUP INT PIPE TERM; wait; rm -rf "$work"' EXIT
trap 'exit 130' HUP INT PIPE TERM

build() {
    sh "$root/deploy/build.sh" "$1" "$root/Cargo.toml" boundsdb-cli "$work/$1" >"$work/$1.path"
}
build "$x86_target" &
x86_build=$!
build "$arm_target" &
arm_build=$!
wait "$x86_build"
wait "$arm_build"
x86_file=$(cat "$work/$x86_target.path")
arm_file=$(cat "$work/$arm_target.path")

# A static file names no program interpreter and needs no library.
check_file() {
    headers=$(LC_ALL=C readelf -hldW "$1")
    printf '%s\n' "$headers" | grep -q "Machine: *$2\$" || {
        echo "cross-arch.sh: $1 is not built for $2" >&2
        exit 1
    }
    ! printf '%s\n' "$headers" | grep -q 'INTERP\|(NEEDED)' || {
        echo "cross-arch.sh: $1 is not static" >&2
        exit 1
    }
    # Not in build.sh: a planted program of the audit names its directory on purpose.
    # Not the root alone: a root of /src is part of the remapped library names.
    for path in "$root/apps" "$root/crates" "$root/target" "${CARGO_HOME:-$HOME/.cargo}"; do
        ! LC_ALL=C grep -qaF -e "$path" "$1" || {
            echo "cross-arch.sh: $1 names a directory of this machine: $path" >&2
            exit 1
        }
    done
    digest=$(sha256sum <"$1")
    echo "cross-arch.sh: ${digest%% *}  static $2"
}
commit=$(git -C "$root" describe --always --dirty --abbrev=40 --exclude='*')
echo "cross-arch.sh: commit $commit"
check_file "$x86_file" 'Advanced Micro Devices X86-64'
check_file "$arm_file" AArch64

x86_64() { "$x86_file" "$@"; }
arm64() { "$QEMU_AARCH64" "$arm_file" "$@"; }

label() {
    case $1 in
    arm64) echo "emulated arm64" ;;
    *) echo x86-64 ;;
    esac
}

say() {
    echo "cross-arch.sh: $(label "$1") $2"
}

# run SIDE ARGS...: appends the answer and the notices to $out.
run() {
    "$@" >>"$out" 2>&1 || {
        status=$?
        cat "$out" >&2
        who=$(label "$1")
        shift
        echo "cross-arch.sh: exit $status: $who $*" >&2
        exit 1
    }
}

compare() {
    run "$1" compare "$2" --table "$table" --baseline "$baseline" --candidate "$candidate"
}

# The journey of clean-host.sh, which writes a store and closes it.
write_journey() {
    out=$work/journey-$1.found
    run "$1" init "$2"
    run "$1" sql "$2" <"$sql"
    compare "$1" "$2"
    run "$1" sql "$2" <"$selects"
    compare "$1" "$2"
    say "$1" "wrote and closed a store from fixtures/cli/journey.sql"
    # Identities differ from run to run; everything else is fixed.
    sed 's/"@[a-z0-9]*"/"@"/g' "$root/fixtures/cli/journey.jsonl" >"$work/journey.expected"
    sed 's/"[0-9a-f]\{32\}"/"@"/g' "$out" >"$work/journey.named"
    diff "$work/journey.expected" "$work/journey.named" >&2 || {
        echo "cross-arch.sh: the journey written by $(label "$1") differs from fixtures/cli/journey.jsonl" >&2
        exit 1
    }
}

# report SIDE STORE OUT [ID...]: what a side answers on its own copy, since an open may write.
report() {
    side=$1
    out=$3
    copy=$3.store
    cp -R "$2" "$copy"
    : >"$out"
    shift 3
    run "$side" doctor "$copy"
    run "$side" catalog "$copy"
    run "$side" sql "$copy" <"$selects"
    compare "$side" "$copy"
    for id; do
        run "$side" doctor "$copy" --transaction "$id"
    done
}

# both NAME STORE [ID...]: the two answers on one store have to be the same bytes.
both() {
    what=$1
    from=$2
    shift 2
    report x86_64 "$from" "$work/$what.x86_64" "$@"
    say x86_64 "read $what"
    report arm64 "$from" "$work/$what.arm64" "$@"
    say arm64 "read $what"
    diff "$work/$what.x86_64" "$work/$what.arm64" >&2 || {
        echo "cross-arch.sh: $what differs between x86-64 (<) and emulated arm64 (>)" >&2
        exit 1
    }
}

# exchange NAME STORE FOREIGN INSERT [ID...]: both read, each side adds the same
# transaction to its copy, and the foreign write has to equal the own one.
added=000000000000000000000000000000a1
exchange() {
    name=$1
    store=$2
    foreign=$3
    case $foreign in
    arm64) own=x86_64 ;;
    *) own=arm64 ;;
    esac
    insert=$4
    shift 4
    both "$name" "$store" "$@"
    printf "BEGIN TRANSACTION ID '%s';\n%s;\nCOMMIT;\n" "$added" "$insert" >"$work/add.sql"
    for by in "$own" "$foreign"; do
        out=$work/$name.$by.write
        run "$by" sql "$work/$name.$by.store" <"$work/add.sql"
        say "$by" "added transaction $added to $name"
    done
    diff "$work/$name.$own.write" "$work/$name.$foreign.write" >&2 || {
        echo "cross-arch.sh: $name: $(label "$foreign") (>) answered the write unlike $(label "$own") (<)" >&2
        exit 1
    }
    # `settled` says where a store stands, so it is no part of the format.
    diff -r -x settled "$work/$name.$own.store" "$work/$name.$foreign.store" >&2 || {
        echo "cross-arch.sh: $name: the files written by $(label "$foreign") differ from those written by $(label "$own")" >&2
        exit 1
    }
    both "$name-after-$foreign" "$work/$name.$foreign.store" "$@" "$added"
    after=$work/$name-after-$foreign.$own
    report "$own" "$work/$name.$own.store" "$work/$name.own" "$@" "$added"
    diff "$work/$name.own" "$after" >&2 || {
        echo "cross-arch.sh: $name: the store written by $(label "$foreign") (>) differs from the one written by $(label "$own") (<)" >&2
        exit 1
    }
    grep -q '"extra"' "$after" && grep -q "\"$added\",\"status\":\"committed\"" "$after" || {
        echo "cross-arch.sh: $name lost the transaction that $(label "$foreign") added" >&2
        exit 1
    }
}

selects=$work/journey-selects.sql
grep '^SELECT' "$sql" >"$selects"
table=usage
baseline='2 * units'
candidate="CASE class WHEN 'L' THEN 1 WHEN 'M' THEN 2 ELSE 6 END * units"
for writer in x86_64 arm64; do
    case $writer in
    x86_64) reader=arm64 ;;
    *) reader=x86_64 ;;
    esac
    write_journey "$writer" "$work/journey-$writer"
    exchange "journey-$writer" "$work/journey-$writer" "$reader" \
        "INSERT INTO usage (class, units) VALUES ('extra', 7)"
done

# The answers on a golden store, written as the lines of expected.jsonl.
facts() {
    sed -n '1{
s/"schema":"boundsdb.doctor\/1","status":"ok",/"store":"'"$2"'",/
s/"log_bytes":"[0-9]*",//
s/"tables":"\([0-9]*\)"/"tables":\1/
s/{"kind":"\([A-Z_]*\)","slot":"\([0-9]*\)","revision":"\([0-9]*\)","offset":"\([0-9]*\)","length":"\([0-9]*\)"}/"\1 \2 \3 \4 \5"/g
p
}' "$1"
    catalog=$(sed -n '2{
:join
s/\({"id":"[0-9]*","kind":"[a-z]*","columns":\["[^]]*\)","/\1,/
t join
s/{"id":"[0-9]*","kind":"\([a-z]*\)","columns":\["\([^"]*\)"\]}/"\1 \2"/g
s/{"id":"[0-9]*","sql":\("\([^"\\]\|\\.\)*"\)}/\1/g
s/{"id":"\([0-9]*\)","name":"\([^"]*\)","type":"\([^"]*\)","nullable":true}/"\1 \2 \3 null"/g
s/{"id":"\([0-9]*\)","name":"\([^"]*\)","type":"\([^"]*\)","nullable":false}/"\1 \2 \3 not null"/g
s/^{"schema":"boundsdb.catalog\/1",\([^[]*\),"tables":\[/{\1}\n/
s/\]}$//
s/},{"id":\("[0-9]*","name":"[^"]*","rows":\)/}\n{"table":\1/g
s/\n{"id":/\n{"table":/
p
}' "$1")
    printf '%s\n' "$catalog" | sed -n 1p
    statement=0
    for of in every goods; do
        statement=$((statement + 1))
        printf '%s\n' "$catalog" | grep "\"name\":\"$of\",\"rows\""
        grep "\"statement\":$statement,\"kind\":\"rows\"" "$1" |
            sed 's/.*"rows":\[\[/[/;s/\]\]}$/]/;s/\],\[/]\n[/g' |
            sed 's/\([[,]\)\(true\|false\)/\1"\2"/g;s/.*/{"in":"'"$of"'","row":&}/'
    done
    sed -n 's/.*"transaction":{"id":"\([0-9a-f]*\)","status":"committed",\("revision":"[0-9]*"\)}}$/{"transaction":"\1",\2}/p' "$1"
}

selects=$work/golden-selects.sql
printf 'SELECT * FROM every;\nSELECT * FROM goods;\n' >"$selects"
table=goods
baseline=amount
candidate='2 * amount'
# Lines 1 and 2 of expected.jsonl describe the two stores, the rest holds for both.
line=0
for golden_name in closed replay; do
    line=$((line + 1))
    set --
    for n in 1 2 3 4 5 6 7 8; do
        set -- "$@" "0000000000000000000000000000000$n"
    done
    exchange "golden-$golden_name" "$golden/$golden_name" arm64 \
        "INSERT INTO goods VALUES (3, 'extra', 'x', 1, 0.50);
INSERT INTO every VALUES (true, -1, -2, -3, -4, -5.25, 'extra', X'00ff',
    CAST('2000-02-29' AS DATE), CAST('2000-02-29 23:59:59.000001' AS TIMESTAMP))" "$@"
    {
        sed -n "${line}p" "$golden/expected.jsonl"
        sed 1,2d "$golden/expected.jsonl"
    } >"$work/$golden_name.expected"
    facts "$work/golden-$golden_name.x86_64" "$golden_name" >"$work/$golden_name.facts"
    diff "$work/$golden_name.expected" "$work/$golden_name.facts" >&2 || {
        echo "cross-arch.sh: golden store $golden_name differs from fixtures/format/v1/expected.jsonl" >&2
        exit 1
    }
    echo "cross-arch.sh: golden store $golden_name matches fixtures/format/v1/expected.jsonl"
done

echo "cross-arch.sh: commit $commit: x86-64 and emulated arm64 answered every store with equal bytes"
