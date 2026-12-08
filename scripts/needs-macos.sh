#!/usr/bin/env bash
# Print `true` when the change from BASE to HEAD can build or behave differently on macOS, else
# `false`. Pull requests that print `false` skip the macOS build: the Linux and Windows builds
# already cover code that every desktop shares, and macOS runners are the scarcest in CI.
set -euo pipefail

base=$1
head=$2

# Dependencies, build scripts, toolchain, CI and macOS packaging can change any platform's build.
always='(^|/)(Cargo\.toml|Cargo\.lock|build\.rs|rust-toolchain(\.toml)?)$|^\.cargo/|^\.github/workflows/build\.yml$|macos|apple'
# Code compiled for macOS but not for Linux: macOS-only paths and paths that exclude only Linux.
mac_code='target_os *= *"macos"|target_vendor *= *"apple"|not\(target_os *= *"linux"\)|objc2|core_foundation|cocoa'

while IFS= read -r path; do
  [[ -n "$path" ]] || continue
  if [[ "$path" =~ $always ]]; then echo true; exit 0; fi
  # A deleted file has no content at HEAD; its removal can still break the macOS build.
  if ! git cat-file -e "$head:$path" 2>/dev/null; then
    [[ "$path" == *.rs ]] && { echo true; exit 0; }
    continue
  fi
  if [[ "$path" == *.rs ]] && git show "$head:$path" | grep -Eq "$mac_code"; then echo true; exit 0; fi
done < <(git diff --name-only "$base" "$head")

echo false
