#!/usr/bin/env bash
# Mercury is Rust. This fails a change that brings in another language or stack:
#   - a new source file in another language (Python, TypeScript, JavaScript, Go, ...);
#   - a new package manifest of another ecosystem (package.json, pyproject.toml, go.mod, ...);
#   - a new Cargo dependency on a different UI or runtime stack than the one Mercury uses (iced).
# Files that already existed at the base are left alone, so editing a test driver is fine. A new
# non-Rust file that is genuinely needed (a fixture, a platform script) is listed in
# .github/rust-only-allow, which a reviewer sees in the same diff.
# An upstream port (branch upstream-sync/*) must also carry Rust: the upstream change ported, or
# the brief having a line starting "Port: none needed" with why.
#
# Usage: scripts/check-rust-only.sh <base-commit> [head-commit] [branch]
set -euo pipefail
base=${1:?base commit}
head=${2:-HEAD}
branch=${3:-}
allow_file=.github/rust-only-allow
for rev in "$base" "$head"; do
  git rev-parse -q --verify "$rev^{tree}" >/dev/null || { echo "check-rust-only: $rev is not a commit or tree here" >&2; exit 2; }
done

foreign_ext='py|pyi|pyx|ipynb|ts|tsx|mts|cts|js|jsx|mjs|cjs|vue|svelte|go|java|kt|kts|scala|rb|php|cs|fs|dart|ex|exs|lua|pl|r|c|cc|cpp|cxx|hpp|m|mm|zig|nim'
foreign_manifest='package\.json|package-lock\.json|npm-shrinkwrap\.json|yarn\.lock|pnpm-lock\.yaml|pnpm-workspace\.yaml|bun\.lockb?|deno\.jsonc?|tsconfig[^/]*\.json|pyproject\.toml|setup\.py|setup\.cfg|requirements[^/]*\.txt|Pipfile(\.lock)?|poetry\.lock|uv\.lock|go\.mod|go\.sum|Gemfile(\.lock)?|composer\.json|pom\.xml|build\.gradle(\.kts)?|CMakeLists\.txt|Makefile'
# Other UI toolkits, web-app shells and language runtimes. Mercury's UI is iced.
foreign_crates='tauri|tauri-build|egui|eframe|slint|gtk|gtk4|relm4|qmetaobject|cxx-qt|dioxus|leptos|yew|sycamore|druid|xilem|fltk|makepad-widgets|freya|napi|napi-derive|neon|deno_core|rusty_v8|v8|boa_engine|rustpython|pyo3-asyncio'

allowed() {
  [[ -f "$allow_file" ]] || return 1
  local pattern
  while IFS= read -r pattern; do
    pattern=${pattern%%#*}; pattern=${pattern%"${pattern##*[![:space:]]}"}
    [[ -z "$pattern" ]] && continue
    # shellcheck disable=SC2053 # the pattern is a glob on purpose
    [[ "$1" == $pattern ]] && return 0
  done < "$allow_file"
  return 1
}

problems=()
rust_changed=0
while IFS= read -r -d '' status && IFS= read -r -d '' path; do
  if [[ "$status" == R* || "$status" == C* ]]; then
    IFS= read -r -d '' path
  fi
  [[ "$path" == crates/*.rs ]] && [[ "$status" != D ]] && rust_changed=1
  [[ "$status" == A* || "$status" == R* || "$status" == C* ]] || continue
  name=${path##*/}
  if [[ "$name" =~ ^($foreign_manifest)$ ]] && ! allowed "$path"; then
    problems+=("$path: a package manifest of another ecosystem")
  elif [[ "$name" =~ \.($foreign_ext)$ ]] && ! allowed "$path"; then
    problems+=("$path: new ${name##*.} source; Mercury is Rust (port it, or list it in $allow_file with why)")
  fi
done < <(git diff --name-status -z -M --diff-filter=ACMRD "$base" "$head")

while IFS= read -r manifest; do
  allowed "$manifest" && continue
  while IFS= read -r line; do
    crate=$(sed -nE 's/^\+[[:space:]]*"?([A-Za-z0-9_-]+)"?[[:space:]]*=.*/\1/p' <<<"$line")
    if [[ -n "$crate" && "$crate" =~ ^($foreign_crates)$ ]]; then
      problems+=("$manifest: adds the $crate crate, a different UI or runtime stack than Mercury's (iced)")
    fi
  done < <(git diff -U0 "$base" "$head" -- "$manifest" | grep -E '^\+[^+]' || true)
done < <(git diff --name-only --diff-filter=AM "$base" "$head" -- '*Cargo.toml')

if [[ "$branch" == upstream-sync/* ]] && (( rust_changed == 0 )); then
  if ! git diff "$base" "$head" -- 'upstream/ports/*.md' | grep -E '^\+Port: none needed[[:space:][:punct:]]+[^[:space:][:punct:]]' >/dev/null; then
    problems+=("upstream port with no Rust change: port the upstream change into crates/, or start a line of its brief with \"Port: none needed\" and why")
  fi
fi

if (( ${#problems[@]} )); then
  printf 'Not Rust-only:\n' >&2
  printf '  - %s\n' "${problems[@]}" >&2
  exit 1
fi
echo "Rust-only: ok"
