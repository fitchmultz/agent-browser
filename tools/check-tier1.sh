#!/bin/sh
set -eu
LC_ALL=C
export LC_ALL

BASE_COMMIT="e461e8e92fc8b90d1952259f52b0351045ee6594"

repo_root=$(git rev-parse --show-toplevel)
cd "$repo_root"

tail_tmp=
paths_tmp=
exempt_tmp=
tracked_tmp=
dedup_tmp=
nul_tmp=
cleanup() {
  [ -z "${tail_tmp:-}" ] || rm -f -- "$tail_tmp"
  [ -z "${paths_tmp:-}" ] || rm -f -- "$paths_tmp"
  [ -z "${exempt_tmp:-}" ] || rm -f -- "$exempt_tmp"
  [ -z "${tracked_tmp:-}" ] || rm -f -- "$tracked_tmp"
  [ -z "${dedup_tmp:-}" ] || rm -f -- "$dedup_tmp"
  [ -z "${nul_tmp:-}" ] || rm -f -- "$nul_tmp"
  trap - EXIT INT TERM
}
trap cleanup EXIT
trap 'cleanup; exit 130' INT
trap 'cleanup; exit 143' TERM

# 1. Verify AGENTS.override.md ends with the exact bytes of AGENTS.md.
if [ ! -f AGENTS.md ]; then
  printf 'check-tier1.sh: missing AGENTS.md\n' >&2
  exit 1
fi
if [ ! -f AGENTS.override.md ]; then
  printf 'check-tier1.sh: missing AGENTS.override.md\n' >&2
  exit 1
fi

agents_bytes=$(wc -c < AGENTS.md | tr -d '[:space:]')
override_bytes=$(wc -c < AGENTS.override.md | tr -d '[:space:]')
if [ "$override_bytes" -lt "$agents_bytes" ]; then
  printf 'check-tier1.sh: AGENTS.override.md (%s bytes) is smaller than AGENTS.md (%s bytes)\n' \
    "$override_bytes" "$agents_bytes" >&2
  exit 1
fi

tail_tmp=$(mktemp)
tail -c "$agents_bytes" AGENTS.override.md > "$tail_tmp"
if ! cmp -s "$tail_tmp" AGENTS.md; then
  printf 'check-tier1.sh: AGENTS.override.md does not end with the exact bytes of AGENTS.md\n' >&2
  cmp "$tail_tmp" AGENTS.md >&2 || :
  exit 1
fi

# 2. Verify upstream base commit exists in git history.
if ! git cat-file -e "${BASE_COMMIT}^{commit}" 2>/dev/null; then
  printf 'check-tier1.sh: upstream base commit %s not found in git history (ensure fetch-depth: 0)\n' \
    "$BASE_COMMIT" >&2
  exit 1
fi

# 3. Collect Tier 1 upstream-verbatim paths: fixed Tier 1 files plus every
#    file marked size-exempt in .gitattributes.
paths_tmp=$(mktemp)
exempt_tmp=$(mktemp)
tracked_tmp=$(mktemp)
dedup_tmp=$(mktemp)
nul_tmp=$(mktemp)

printf '%s\n' \
  'AGENTS.md' \
  'cli/tests/cli_integration/session_limit_cli.rs' \
  'pip/macos/main.swift' > "$paths_tmp"

git ls-files -z > "$tracked_tmp"
if [ -s "$tracked_tmp" ]; then
  xargs -0 -n 64 sh -ec '
    attrs=$(git check-attr size-exempt -- "$@")
    for f do
      IFS= read -r attr
      case "${attr##*: }" in
        set|true|TRUE|True|yes|YES|Yes|1|table|TABLE|Table)
          printf "%s\n" "$f"
          ;;
      esac
    done <<EOF
$attrs
EOF
  ' sh < "$tracked_tmp" > "$exempt_tmp"
  cat "$exempt_tmp" >> "$paths_tmp"
fi

sort -u "$paths_tmp" > "$dedup_tmp"
tr '\n' '\000' < "$dedup_tmp" > "$nul_tmp"

if ! xargs -0 git diff --exit-code "${BASE_COMMIT}" -- < "$nul_tmp"; then
  printf 'check-tier1.sh: Tier 1 upstream-verbatim files diverged from %s\n' \
    "$BASE_COMMIT" >&2
  exit 1
fi
