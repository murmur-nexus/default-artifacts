# Test fixtures

No file here is edited by hand.

## `artifacts-index.json`

A schema 1 index of six published versions from four releases of `murmur-nexus/murmur-artifacts`:
`driver-anthropic` 0.22.0, `skill-create-manifest` 0.18.0 and `tool-git` 0.9.0 from `v0.42.0`, and
`tool-editor` 0.12.0 (`v0.32.0`) with 0.11.0 (`v0.31.0`) before it. `scripts/convert-index.sh`
wrote it with `mur index` from the release assets, over the schema_version 2 index on `v0.48.0`
cut down to those versions and `tool-git` 0.6.0, which it left out because its payloads are
per-platform:

```bash
gh release download v0.48.0 --repo murmur-nexus/murmur-artifacts --pattern artifacts-index.json
jq '{"driver-anthropic": ["0.22.0"], "skill-create-manifest": ["0.18.0"],
     "tool-editor": ["0.12.0", "0.11.0"], "tool-git": ["0.9.0", "0.6.0"]} as $keep
    | .artifacts |= map(select($keep[.name]) | .name as $n
        | .versions |= map(select(.version | IN($keep[$n][]))))' \
   artifacts-index.json > trimmed.json
scripts/convert-index.sh trimmed.json -o tools/tool-registry-search/tests/fixtures/artifacts-index.json
```

## `artifacts-index-schema-version-2.json`

An index in the earlier `schema_version` 2 format, which the tool refuses. Written by `mur index`
from murmur commit `57012159bc0b8d981f58105181197f8d4d184eb3`. The file is frozen.

## `artifacts-index-schema-version-1.json`

The index the repository kept at tag `v0.24.0`, verbatim, whose `schema_version` is the string
`"1"`. The tool refuses it the same way:

```bash
git show v0.24.0:artifacts-index.json > tools/tool-registry-search/tests/fixtures/artifacts-index-schema-version-1.json
```
