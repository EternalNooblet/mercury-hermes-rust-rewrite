#!/usr/bin/env bash
# Print `true` when the change from BASE to HEAD may build or behave differently on macOS, else
# `false`. Pull requests that print `false` skip the macOS build: the Linux and Windows builds cover
# code that compiles the same everywhere, and macOS runners are the scarcest in CI.
#
# It skips only what it can show is platform-neutral, and says `true` for anything else:
#   - a non-Rust file skips only on the known-neutral list below (docs, other workflows, images);
#   - a Rust file skips only when neither revision has a platform `cfg` (`target_os`, `unix`,
#     `windows`, `target_family`, ... in `cfg(...)`, `cfg!(...)` or `cfg_attr(...)`, however it is
#     spelled or split across lines), and no module declaration above it is gated on one.
#
# Usage: scripts/needs-macos.sh <base> <head>
set -euo pipefail
base=$1
head=$2

# Paths whose change cannot alter what macOS builds or runs. Anything not listed needs macOS.
neutral='\.md$|^docs/|^upstream/ports/|^\.standards/|^demon-docs\.toml$|^LICENSE|^\.gitignore$|^\.github/(ISSUE_TEMPLATE/|PULL_REQUEST_TEMPLATE|CODEOWNERS$|dependabot\.yml$|rust-only-allow$)|^\.github/workflows/(standards|security|upstream-sync|warm-cache|ci-review|main-red)\.yml$|\.(png|svg|ico|jpe?g|gif|webp)$'

show() { git show "$1:$2" 2>/dev/null || true; }

# Exit 0 when the Rust source on stdin has a cfg predicate that names a platform.
platform_cfg() {
  perl -0777 -ne '
    while (/\bcfg(?:_attr)?\s*!?\s*(\((?:[^()]++|(?1))*\))/g) {
      if ($1 =~ /\b(?:target_(?:os|family|vendor|env|arch)|unix|windows)\b/) { $found = 1; last }
    }
    END { exit($found ? 0 : 1) }'
}

# Exit 0 when the Rust source on stdin declares `mod NAME` behind a platform cfg attribute.
gated_mod() {
  NAME=$1 perl -0777 -ne '
    my $name = quotemeta $ENV{NAME};
    while (/((?:\s*(?:#\[(?:[^\[\]]++|\[(?-1)\])*\]|\/\/[^\n]*))*)\s*(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+$name\s*[;{]/g) {
      my $attrs = $1;
      while ($attrs =~ /\bcfg(?:_attr)?\s*(\((?:[^()]++|(?1))*\))/g) {
        if ($1 =~ /\b(?:target_(?:os|family|vendor|env|arch)|unix|windows)\b/) { $found = 1 }
      }
    }
    END { exit($found ? 0 : 1) }'
}

# Exit 0 when any module above PATH is declared behind a platform cfg, in either revision.
gated_ancestor() {
  local file=$1 dir name parent found
  while :; do
    dir=${file%/*}
    if [[ ${file##*/} == mod.rs ]]; then name=${dir##*/}; dir=${dir%/*}; else name=${file##*/}; name=${name%.rs}; fi
    [[ $name == lib || $name == main ]] && return 1
    found=
    for parent in "$dir.rs" "$dir/mod.rs" "$dir/lib.rs" "$dir/main.rs"; do
      [[ $parent == "$file" ]] && continue
      for rev in "$base" "$head"; do
        if show "$rev" "$parent" | grep -Eq "(^|[^[:alnum:]_])mod[[:space:]]+$name([^[:alnum:]_]|\$)"; then
          found=$parent
          show "$rev" "$parent" | gated_mod "$name" && return 0
        fi
      done
      [[ -n $found ]] && break
    done
    [[ -n $found ]] || return 1
    file=$found
  done
}

while IFS= read -r path; do
  [[ -n "$path" ]] || continue
  if [[ "$path" == *.rs && "$path" != vendor/* ]]; then
    for rev in "$base" "$head"; do
      show "$rev" "$path" | platform_cfg && { echo true; exit 0; }
    done
    gated_ancestor "$path" && { echo true; exit 0; }
  elif ! [[ "$path" =~ $neutral ]]; then
    echo true; exit 0
  fi
done < <(git diff --name-only --no-renames "$base" "$head")

echo false
