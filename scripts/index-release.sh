#!/usr/bin/env bash
# Write a release's artifacts-index.json with `mur index`, then hold it to the bytes gate.
#
# The index is schema 1, every artifact in scope `murmur` (the scope
# `mur install murmur/<name>@<version>` resolves to this repository), and lists every
# version of every artifact: the ones
# packed into <release-dir> by this release, merged with every version the previous
# release's index already carried. `mur install` reads the index of the latest
# release only, so a version not carried forward here stops being installable. A name
# listed in scripts/retired-artifacts.txt is not carried forward on purpose.
#
# A version is a promise about bytes. `mur install` writes a payload's sha256 into
# the consumer's murmur.lock and a store that holds <name>/<version> never fetches
# it again, so a version republished with different bytes does not upgrade anyone:
# it fails their next resolve on the pin, with no version to move to. `mur index
# --merge` replaces such a version silently, so the gate is here:
#
#   bytes gate      every name@version in both the previous index and the new one
#                   must carry the identical sha256. A mismatch is the artifact's
#                   payload changing at an unchanged version; the fix is to bump its
#                   version: `version:` in its murmur.yaml, or `metadata.version` in a
#                   skill's SKILL.md.
#   fit gate        the newest version of every artifact this release adds must fit
#                   the WIT level of the `mur` that indexed it, as `mur search` reports
#                   it. A version that fits no level is refused by `mur install`.
#
# On either failure the new artifacts-index.json is deleted, so a release that runs
# this before uploading uploads no index that breaks a promise.
#
# Running it again over the same assets, with --previous set to its own output,
# reproduces that output byte for byte: `mur index` sorts everything and writes no
# timestamp.
#
# Usage:   scripts/index-release.sh <release-dir> --release <tag> [--previous <index.json>]
#            --release   the tag the assets in <release-dir> are uploaded to.
#            --previous  the latest published release's artifacts-index.json, schema 1
#                        (scripts/convert-index.sh rewrites an earlier format).
#                        Omitted only for the first release that has none.
# Output:  mur index's summary line, then the gate's verdict.
#          Writes <release-dir>/artifacts-index.json.
# Exit:    0 — index written and both gates passed
#          1 — a gate failed or mur index refused; no index is left behind
#          2 — usage error
#
# `mur` is $MUR_BIN, else `mur` on PATH, and must have the `index` subcommand.
# Requires `jq`.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$SCRIPT_DIR/lib/common.sh"
REPO="murmur-nexus/murmur-artifacts"

usage() {
    echo "usage: $0 <release-dir> --release <tag> [--previous <index.json>]" >&2
    exit 2
}

RELEASE_DIR="" TAG="" PREVIOUS=""
while [ $# -gt 0 ]; do
    case "$1" in
        --release)  [ $# -ge 2 ] || usage; TAG="$2"; shift 2 ;;
        --previous) [ $# -ge 2 ] || usage; PREVIOUS="$2"; shift 2 ;;
        -*) echo "error: unknown option '$1'" >&2; usage ;;
        *) [ -z "$RELEASE_DIR" ] || usage; RELEASE_DIR="$1"; shift ;;
    esac
done
[ -n "$RELEASE_DIR" ] && [ -n "$TAG" ] || usage

require_mur
command -v jq >/dev/null || { echo "error: jq is required" >&2; exit 1; }

if [ ! -d "$RELEASE_DIR" ]; then
    echo "error: $RELEASE_DIR is not a directory" >&2
    exit 1
fi
INDEX="$RELEASE_DIR/artifacts-index.json"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# The previous index is copied aside first: --previous may name the very file this
# run overwrites, and the gate needs the published one after the merge.
merge=()
if [ -n "$PREVIOUS" ]; then
    if ! jq -e . "$PREVIOUS" >/dev/null 2>&1; then
        echo "error: --previous $PREVIOUS is not a readable JSON file" >&2
        exit 1
    fi
    if ! jq -e '.schema == 1' "$PREVIOUS" >/dev/null; then
        echo "error: --previous $PREVIOUS is not a schema 1 index; rewrite it with scripts/convert-index.sh" >&2
        exit 1
    fi
    cp "$PREVIOUS" "$WORK/previous.json"

    # Drop every name scripts/retired-artifacts.txt lists, so the merge does not carry it
    # forward. The bytes gate compares only versions both indexes hold, so a dropped name
    # never trips it. A retired name still in this checkout is a mistake: refuse it.
    retired="$(sed -e 's/#.*//' -e 's/[[:space:]]//g' "$SCRIPT_DIR/retired-artifacts.txt" | grep -v '^$' || true)"
    if [ -n "$retired" ]; then
        live="$(bash "$SCRIPT_DIR/list-artifacts.sh" | cut -f2)"
        clash="$(comm -12 <(sort -u <<< "$retired") <(sort -u <<< "$live"))"
        if [ -n "$clash" ]; then
            echo "error: retired-artifacts.txt names an artifact this checkout still builds: $(paste -sd ' ' - <<< "$clash")" >&2
            exit 1
        fi
        jq --indent 2 --argjson drop "$(jq -R . <<< "$retired" | jq -s .)" \
            '.artifacts |= map(select(.name as $n | $drop | index($n) | not))' \
            "$WORK/previous.json" > "$WORK/previous.filtered.json"
        mv "$WORK/previous.filtered.json" "$WORK/previous.json"
        echo "Dropping retired artifact(s) from the previous index: $(paste -sd ' ' - <<< "$retired")"
    fi

    merge=(--merge "$WORK/previous.json")
    echo "Merging the previous index $PREVIOUS (copied to $WORK/previous.json)."
fi

if ! "$MUR" index "$RELEASE_DIR" --repo "$REPO" --release "$TAG" ${merge[@]+"${merge[@]}"} -o "$INDEX"; then
    rm -f "$INDEX"
    echo "error: mur index refused the assets in $RELEASE_DIR (see above)" >&2
    exit 1
fi

# The file an artifact's version is written in, for the fix the gate names: a
# skill's SKILL.md front block, any other artifact's murmur.yaml, told apart by
# list-artifacts.sh's runtime column. Falls back to a bare name when the artifact
# is not in this checkout (one only an older release carried, say).
version_file() {
    bash "$SCRIPT_DIR/list-artifacts.sh" 2>/dev/null | awk -F'\t' -v n="$1" '
        $2 == n { print $1 ($4 == "skill" ? "/SKILL.md (metadata.version)" : "/murmur.yaml"); found = 1 }
        END { if (!found) print "<category>/" n "/murmur.yaml" }'
}

fail=0

# ---- bytes gate -------------------------------------------------------------------
# One line per version present on both sides whose sha256 differs: name, version, file,
# published sha256, new sha256. A schema 1 index holds an artifact's newest version
# inline and every older one under previous_versions.
if [ -n "$PREVIOUS" ]; then
    mismatches="$(jq -r -n --slurpfile old "$WORK/previous.json" --slurpfile new "$INDEX" '
        def digests($idx):
            [ $idx.artifacts[] as $a
              | ([{ version: $a.version, sha256: $a.sha256 }] + $a.previous_versions)[]
              | { key: "\($a.name)@\(.version)", value: .sha256 } ]
            | from_entries;
        digests($old[0]) as $o | digests($new[0]) as $n
        | ($o | keys[]) as $k
        | select($n | has($k))
        | select($o[$k] != $n[$k])
        | ($k | split("@")) as [$name, $version]
        | [$name, $version, "\($name)-\($version).mur.zip", $o[$k], $n[$k]]
        | @tsv
    ')"
    if [ -n "$mismatches" ]; then
        fail=1
        echo "error: a published version would be republished with different bytes:" >&2
        last=""
        while IFS=$'\t' read -r name version file old new; do
            if [ "$name@$version" != "$last" ]; then
                [ -z "$last" ] || echo "    bump its version in $(version_file "${last%@*}")" >&2
                echo "  $name@$version" >&2
                last="$name@$version"
            fi
            echo "    $file: published sha256 $old, new sha256 $new" >&2
        done <<< "$mismatches"
        echo "    bump its version in $(version_file "${last%@*}")" >&2
    fi
fi

# ---- fit gate ---------------------------------------------------------------------
# `mur search` prints, under its table, one line per artifact whose newest version does
# not fit this mur: `murmur/<name>: <version> needs <interface>, this mur serves …`.
# Only the artifacts this release adds a version to are held to it; an older artifact
# the index carries forward stays as it was published.
added="$(jq -r --arg tag "$TAG" '
    .artifacts[] | select(([{ release }] + .previous_versions) | any(.release == $tag)) | .name
' "$INDEX")"
mkdir -p "$WORK/home"
if ! listing="$(HOME="$WORK/home" "$MUR" search "" --index "$INDEX" --limit 100000 2>&1)"; then
    fail=1
    echo "error: mur search could not read the index it just wrote:" >&2
    printf '%s\n' "$listing" | sed 's/^/  /' >&2
else
    unfit="$(grep -E '^murmur/[^:]+: ' <<< "$listing" \
        | awk -F': ' 'NR == FNR { added[$0] = 1; next } { n = $1; sub(/^murmur\//, "", n); if (n in added) print }' \
            <(printf '%s\n' "$added") - || true)"
    if [ -n "$unfit" ]; then
        fail=1
        echo "error: the newest version of these artifacts fits no WIT level of $("$MUR" version | head -1), so 'mur install' refuses it:" >&2
        while IFS= read -r v; do echo "  $v" >&2; done <<< "$unfit"
        echo "  Rebuild them against this repo's wit/ mirror." >&2
    fi
fi

if [ "$fail" -ne 0 ]; then
    rm -f "$INDEX"
    echo "error: $INDEX deleted; nothing from this run may be published" >&2
    exit 1
fi

echo "Bytes gate passed: no published version changed its bytes. Fit gate passed: every version this release adds fits $("$MUR" version | head -1)."
echo "Wrote $INDEX"
