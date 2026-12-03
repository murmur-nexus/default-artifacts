#!/usr/bin/env bash
# Rewrite an artifacts-index.json written in the schema_version 2 format as a schema 1
# index, from the release assets it lists.
#
# `mur index --merge` reads only a schema 1 index, and a schema_version 2 index cannot be
# rewritten field by field: schema 1 splits each version's interfaces into `exports` and
# `imports`, which only the payload records. So every version the old index lists is
# downloaded from the release that holds it and indexed again with `mur index`, one run
# per release, oldest release first, each merging the runs before it. The result lists
# the same versions, released where they were, and every digest is checked against the
# old index: a payload whose sha256 differs fails the run.
#
# A version whose assets are per-platform (a native tool's
# `<name>-<version>-<platform>.mur.zip`) has no schema 1 form and is left out; each one
# is named on stderr.
#
# Usage:   scripts/convert-index.sh <old-index.json> -o <new-index.json> [--downloads <dir>]
#                                   [--repo <owner>/<repo>]
#            -o           the schema 1 index to write. May name <old-index.json>.
#            --repo       the repository whose releases hold the assets, and whose name
#                         `mur index` derives each artifact's scope from. Default:
#                         murmur-nexus/murmur-artifacts.
#            --downloads  where the assets are fetched to, as <dir>/<release>/<file>. A
#                         file already there is not fetched again. Default: a temporary
#                         directory, removed on exit.
# Output:  one line per release indexed, one per version left out, then the counts.
# Exit:    0 — the schema 1 index is written
#          1 — a download failed, mur index refused a release, or a digest differs;
#              nothing is written
#          2 — usage error
#
# `mur` is $MUR_BIN, else `mur` on PATH, and must have the `index` subcommand.
# Requires `jq` and `gh`; gh reads GH_TOKEN for the download.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$SCRIPT_DIR/lib/common.sh"
REPO="murmur-nexus/murmur-artifacts"

usage() {
    echo "usage: $0 <old-index.json> -o <new-index.json> [--downloads <dir>] [--repo <owner>/<repo>]" >&2
    exit 2
}

OLD="" OUT="" DOWNLOADS=""
while [ $# -gt 0 ]; do
    case "$1" in
        -o) [ $# -ge 2 ] || usage; OUT="$2"; shift 2 ;;
        --downloads) [ $# -ge 2 ] || usage; DOWNLOADS="$2"; shift 2 ;;
        --repo) [ $# -ge 2 ] || usage; REPO="$2"; shift 2 ;;
        -*) echo "error: unknown option '$1'" >&2; usage ;;
        *) [ -z "$OLD" ] || usage; OLD="$1"; shift ;;
    esac
done
[ -n "$OLD" ] && [ -n "$OUT" ] || usage

require_mur
command -v jq >/dev/null || { echo "error: jq is required" >&2; exit 1; }
command -v gh >/dev/null || { echo "error: gh is required" >&2; exit 1; }

if ! jq -e '.schema_version == 2' "$OLD" >/dev/null 2>&1; then
    echo "error: $OLD is not a schema_version 2 artifact index" >&2
    exit 1
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
[ -n "$DOWNLOADS" ] || DOWNLOADS="$WORK/downloads"
mkdir -p "$DOWNLOADS"

# <release>\t<name>\t<version>\t<file>\t<sha256> for every version with one asset and no
# platform; <name>\t<version>\t<files> for every version left out.
jq -r '
    .artifacts[] as $a | $a.versions[]
    | select((.assets | length) == 1 and (.assets[0] | has("platform") | not))
    | [.release, $a.name, .version, .assets[0].file, .assets[0].sha256] | @tsv
' "$OLD" > "$WORK/plan.tsv"
jq -r '
    .artifacts[] as $a | $a.versions[]
    | select((.assets | length) != 1 or (.assets[0] | has("platform")))
    | [$a.name, .version, (.assets | map(.file) | join(", "))] | @tsv
' "$OLD" > "$WORK/left-out.tsv"

while IFS=$'\t' read -r name version files; do
    echo "left out: $name@$version has per-platform assets ($files), which a schema 1 index cannot list" >&2
done < "$WORK/left-out.tsv"

if [ ! -s "$WORK/plan.tsv" ]; then
    echo "error: $OLD lists no version a schema 1 index can hold" >&2
    exit 1
fi

INDEX="$WORK/artifacts-index.json"
releases=0
for release in $(cut -f1 "$WORK/plan.tsv" | sort -u | sort -V); do
    dir="$WORK/releases/$release"
    mkdir -p "$dir" "$DOWNLOADS/$release"
    while IFS=$'\t' read -r _release _name _version file _sha256; do
        if [ ! -f "$DOWNLOADS/$release/$file" ]; then
            if ! gh release download "$release" --repo "$REPO" --pattern "$file" \
                --dir "$DOWNLOADS/$release" 2> "$WORK/gh-error.txt"; then
                echo "error: could not download $file from release $release of $REPO:" >&2
                sed 's/^/  /' "$WORK/gh-error.txt" >&2
                exit 1
            fi
        fi
        cp "$DOWNLOADS/$release/$file" "$dir/$file"
    done < <(awk -F'\t' -v r="$release" '$1 == r' "$WORK/plan.tsv")

    merge=()
    [ ! -f "$INDEX" ] || merge=(--merge "$INDEX")
    if ! "$MUR" index "$dir" --repo "$REPO" --release "$release" ${merge[@]+"${merge[@]}"} -o "$INDEX"; then
        echo "error: mur index refused the assets of release $release (see above)" >&2
        exit 1
    fi
    releases=$((releases + 1))
done

# Every version kept must carry the digest the old index published for it.
mismatches="$(jq -r -n --rawfile plan "$WORK/plan.tsv" --slurpfile new "$INDEX" '
    ([ $new[0].artifacts[] as $a
       | ([{ version: $a.version, sha256: $a.sha256 }] + $a.previous_versions)[]
       | { key: "\($a.name)@\(.version)", value: .sha256 } ] | from_entries) as $n
    | $plan | split("\n")[] | select(length > 0) | split("\t") as [$r, $name, $v, $f, $sha]
    | select($n["\($name)@\($v)"] != $sha)
    | "\($name)@\($v) (\($f), release \($r)): published sha256 \($sha), indexed \($n["\($name)@\($v)"] // "(absent)")"
')"
if [ -n "$mismatches" ]; then
    echo "error: these versions do not carry the digest the old index published:" >&2
    printf '%s\n' "$mismatches" | sed 's/^/  /' >&2
    exit 1
fi

mv "$INDEX" "$OUT"
echo "Wrote $OUT: $(wc -l < "$WORK/plan.tsv" | tr -d ' ') version(s) from $releases release(s), $(wc -l < "$WORK/left-out.tsv" | tr -d ' ') left out."
