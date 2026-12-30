#!/bin/sh
set -eu
LC_ALL=C
export LC_ALL

repo_root=$(git rev-parse --show-toplevel)
cd "$repo_root"

status=0
workflow_count=0

for workflow in .github/workflows/*.yml .github/workflows/*.yaml; do
  [ -f "$workflow" ] || continue
  workflow_count=$((workflow_count + 1))

  if ! awk -v file="$workflow" '
    BEGIN { bad = 0 }
    {
      line = $0
      sub(/\r$/, "", line)
      if (line ~ /^[[:space:]]*#/) next
      if (match(line, /^[[:space:]]*(-[[:space:]]+)?uses:[[:space:]]*/)) {
        val = substr(line, RLENGTH + 1)
        sub(/[[:space:]]+#.*$/, "", val)
        sub(/[[:space:]]+$/, "", val)
        if ((substr(val, 1, 1) == "\"" && substr(val, length(val), 1) == "\"") ||
            (substr(val, 1, 1) == "\047" && substr(val, length(val), 1) == "\047")) {
          val = substr(val, 2, length(val) - 2)
        }
        if (val ~ /^\.\//) next

        at = index(val, "@")
        if (at == 0) {
          printf "%s:%d: unpinned uses: %s (expected @<40-hex-sha>)\n", file, NR, val > "/dev/stderr"
          bad = 1
          next
        }
        ref = substr(val, at + 1)
        if (length(ref) != 40 || ref !~ /^[0-9a-f]+$/) {
          printf "%s:%d: unpinned uses: %s (ref \"%s\" is not a 40-hex commit SHA)\n", file, NR, val, ref > "/dev/stderr"
          bad = 1
        }
      }
    }
    END { exit bad }
  ' "$workflow"; then
    status=1
  fi
done

if [ "$workflow_count" -eq 0 ]; then
  printf 'check-pins.sh: no workflow files found in .github/workflows/\n' >&2
  status=1
fi

dockerfile_count=0

for dockerfile in docker/Dockerfile*; do
  [ -f "$dockerfile" ] || continue
  dockerfile_count=$((dockerfile_count + 1))

  if ! awk -v file="$dockerfile" '
    BEGIN { bad = 0 }
    {
      line = $0
      sub(/\r$/, "", line)
      if (line ~ /^[[:space:]]*#/) next
      upper = toupper(line)
      if (match(upper, /^[[:space:]]*FROM[[:space:]]+/)) {
        rest = substr(line, RLENGTH + 1)
        sub(/[[:space:]]+#.*$/, "", rest)
        n = split(rest, tokens, /[[:space:]]+/)
        img = ""
        stage = ""
        for (i = 1; i <= n; i++) {
          if (tokens[i] == "") continue
          if (img == "" && substr(tokens[i], 1, 2) == "--") continue
          if (img == "") {
            img = tokens[i]
            continue
          }
          if (toupper(tokens[i]) == "AS" && i + 1 <= n) {
            stage = tolower(tokens[i + 1])
            break
          }
        }
        if (img == "") {
          printf "%s:%d: malformed FROM instruction\n", file, NR > "/dev/stderr"
          bad = 1
          next
        }
        img_lower = tolower(img)
        if (img_lower != "scratch" && !(img_lower in stages)) {
          idx = index(img, "@sha256:")
          if (idx == 0) {
            printf "%s:%d: unpinned FROM image: %s (expected @sha256:<64-hex-digest>)\n", file, NR, img > "/dev/stderr"
            bad = 1
          } else {
            digest = substr(img, idx + 8)
            if (length(digest) != 64 || digest !~ /^[0-9a-f]+$/) {
              printf "%s:%d: invalid FROM sha256 digest: %s\n", file, NR, img > "/dev/stderr"
              bad = 1
            }
          }
        }
        if (stage != "") {
          stages[stage] = 1
        }
      }
    }
    END { exit bad }
  ' "$dockerfile"; then
    status=1
  fi
done

if [ "$dockerfile_count" -eq 0 ]; then
  printf 'check-pins.sh: no Dockerfile files found in docker/\n' >&2
  status=1
fi

exit "$status"
