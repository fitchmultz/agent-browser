#!/bin/sh
set -eu
LC_ALL=C
export LC_ALL

changes=.fitchhub/upstream-changes.txt

repo_root=$(git rev-parse --show-toplevel)
cd "$repo_root"
IFS= read -r BASE_COMMIT < .fitchhub/upstream-revision

fail() {
  printf 'check-tier1.sh: %s\n' "$*" >&2
  exit 1
}

git cat-file -e "${BASE_COMMIT}^{commit}" 2>/dev/null ||
  fail "upstream base commit $BASE_COMMIT not found (ensure fetch-depth: 0)"
[ -f "$changes" ] || fail "missing $changes"
[ -f AGENTS.md ] || fail 'missing AGENTS.md'
[ -f AGENTS.override.md ] || fail 'missing AGENTS.override.md'

tmp=
cleanup() {
  trap - EXIT INT TERM
  [ -z "$tmp" ] || rm -rf -- "$tmp"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
tmp=$(mktemp -d)

# Prove the override ends with the exact upstream instructions.
agents_bytes=$(wc -c < AGENTS.md)
tail -c "$((agents_bytes))" AGENTS.override.md > "$tmp/agents"
cmp -s "$tmp/agents" AGENTS.md ||
  fail 'AGENTS.override.md does not end with the exact bytes of AGENTS.md'

# The only exclusions are exact paths in the sorted, LF-delimited ledger.
# Keep the upstream tree and everything passed to Git NUL-delimited.
git ls-tree -rz --full-tree --name-only "$BASE_COMMIT" > "$tmp/upstream"
grep -zFxf "$changes" "$tmp/upstream" > "$tmp/listed" || [ "$?" -eq 1 ]
tr '\000' '\n' < "$tmp/listed" > "$tmp/listed-lines"
sort "$tmp/listed-lines" > "$tmp/valid-changes"
diff -u "$changes" "$tmp/valid-changes" ||
  fail "$changes must contain sorted, unique paths that exist upstream"
grep -zFxvf "$changes" "$tmp/upstream" > "$tmp/tier1" ||
  fail 'could not determine Tier 1 paths'

# Fixed and size-exempt paths must be upstream Tier 1, never excluded.
printf '%s\000' \
  'AGENTS.md' \
  'cli/src/native/a11y/axe.min.js' \
  'cli/src/native/react/installHook.js' \
  'cli/tests/cli_integration/session_limit_cli.rs' \
  'pip/macos/main.swift' > "$tmp/protected"

git ls-files -z > "$tmp/tracked"
# Include removed upstream paths, which Git no longer lists in the index.
sort -zu "$tmp/upstream" "$tmp/tracked" > "$tmp/attr-paths"
xargs -0 -n 64 sh -ec '
  [ "$#" -gt 0 ] || exit 0
  attrs=$(git check-attr size-exempt -- "$@")
  for f do
    IFS= read -r attr
    case "${attr##*: }" in
      [Ss][Ee][Tt]|[Tt][Rr][Uu][Ee]|[Yy][Ee][Ss]|1|[Tt][Aa][Bb][Ll][Ee])
        printf "%s\000" "$f"
        ;;
    esac
  done <<EOF
$attrs
EOF
' sh < "$tmp/attr-paths" >> "$tmp/protected"
sort -zu -o "$tmp/tier1" "$tmp/tier1"
sort -zu "$tmp/tier1" "$tmp/protected" > "$tmp/tier1-with-protected"
cmp -s "$tmp/tier1" "$tmp/tier1-with-protected" ||
  fail "a fixed or size-exempt path is absent upstream or listed in $changes"

xargs -0 sh -ec '
  base=$1
  shift
  git --literal-pathspecs diff --exit-code --no-ext-diff --no-textconv --ignore-submodules=none "$base" HEAD -- "$@"
  git --literal-pathspecs diff --exit-code --no-ext-diff --no-textconv --ignore-submodules=none "$base" -- "$@"
' sh "$BASE_COMMIT" < "$tmp/tier1" ||
  fail "Tier 1 paths diverged from $BASE_COMMIT"
