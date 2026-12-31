#!/bin/sh
set -eu
export LC_ALL=C CARGO_BUILD_WARNINGS=deny

repo_root=$(git rev-parse --show-toplevel)
cd "$repo_root"
IFS= read -r base < .fitchhub/upstream-revision
inventory=.fitchhub/upstream-clippy.tsv

# Production warnings must fail independently of Cargo's JSON reporting.
cargo clippy --manifest-path cli/Cargo.toml --bins --locked --message-format=short -- -D warnings

tmp=
cleanup() {
  trap - EXIT INT TERM
  [ -z "$tmp" ] || rm -rf -- "$tmp"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
tmp=$(mktemp -d)

# V19-ABR-7: only the reviewed diagnostics in unchanged upstream tests.
today=$(date -u +%Y%m%d)
if [ "$today" -gt 20270630 ]; then
  printf 'Review the expired upstream Clippy profile in %s.\n' "$inventory" >&2
  exit 1
fi
status=0
cargo clippy --manifest-path cli/Cargo.toml --all-targets --keep-going --locked \
  --quiet --color never --message-format=json -- -D warnings > "$tmp/events" 2> "$tmp/errors" || status=$?
count=$(awk 'END {print NR}' "$inventory")
printf "error: could not compile \`agent-browser\` (bin \"agent-browser\" test) due to %s previous errors\n" \
  "$count" > "$tmp/summary"
if [ "$status" -ne 101 ] || ! cmp -s "$tmp/summary" "$tmp/errors"; then
  printf 'Expected upstream test findings, got Clippy status %s. Review %s.\n' "$status" "$inventory" >&2
  awk 1 "$tmp/errors" >&2
  jq -r 'select(.reason == "compiler-message") | .message.rendered' "$tmp/events" >&2
  exit 1
fi

# Match the whole run, including multiplicity. Never accept a failed build
# with a new target, warning, missing diagnostic, or incomplete event stream.
jq -ers '
  if last != {"reason":"build-finished","success":false} then error("incomplete Clippy run") else . end
  | .[] | select(.reason == "compiler-message")
  | (.message.spans | map(select(.is_primary))) as $spans
  | if .target.name != "agent-browser" or .target.kind != ["bin"] or
       .message.level != "error" or ($spans | length) != 1
    then error(.message.rendered) else . end
  | $spans[0] as $s
  | ["cli/" + $s.file_name, $s.line_start, $s.line_end, $s.column_start, .message.code.code] | @tsv
' "$tmp/events" > "$tmp/actual"
sort -o "$tmp/actual" "$tmp/actual"
cut -f1-5 "$inventory" > "$tmp/expected"
if ! diff -u "$tmp/expected" "$tmp/actual"; then
  jq -r 'select(.reason == "compiler-message") | .message.rendered' "$tmp/events" >&2
  exit 1
fi

# The final column is the first upstream line. Match the full primary span,
# even if a fork edit would trigger the very same lint at the same location.
previous=
while read -r path first last _column _code original; do
  if [ "$path" != "$previous" ]; then
    git show "$base:$path" > "$tmp/upstream"
    previous=$path
  fi
  awk -v start="$original" -v end="$((original + last - first))" 'NR >= start && NR <= end' \
    "$tmp/upstream" > "$tmp/original"
  awk -v start="$first" -v end="$last" 'NR >= start && NR <= end' "$path" > "$tmp/current"
  if ! diff -u "$tmp/original" "$tmp/current"; then
    printf '%s:%s: Clippy finding now touches fork code\n' "$path" "$first" >&2
    exit 1
  fi
done < "$inventory"
