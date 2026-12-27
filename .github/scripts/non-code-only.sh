#!/usr/bin/env bash
# Prints `skip_checks=true` when a change between two commits touches no code,
# else `skip_checks=false`. A change touches no code when every changed file is
# documentation or other non-code content (see is_non_code), and Cargo.toml and
# Cargo.lock, if changed, differ only by the root package's version bump.
# Usage: non-code-only.sh <base> <head>
set -euo pipefail

base=${1:-}
head=${2:-HEAD}

no() { echo "skip_checks=false"; exit 0; }

is_non_code() {
  case "$1" in
    # Tests, fixtures and build inputs may read any file under these.
    src/* | tests/* | build/* | build.rs | vendor/* | examples/* | benchmarks/* | scripts/*) return 1 ;;
    *.md | docs/* | assets/* | LICENSE | LICENSE-* | LICENSE.*) return 0 ;;
    .github/ISSUE_TEMPLATE/* | .github/PULL_REQUEST_TEMPLATE* | .github/CODEOWNERS) return 0 ;;
    *) return 1 ;;
  esac
}

# A push that creates a branch has an all-zero `before` SHA.
[[ -n "$base" && ! "$base" =~ ^0+$ ]] || no
git cat-file -e "$base^{commit}" 2>/dev/null || no
base=$(git merge-base "$base" "$head") || no

changed=$(git diff --name-only "$base" "$head")
[[ -n "$changed" ]] || no

manifests=()
while IFS= read -r f; do
  case "$f" in
    Cargo.toml | Cargo.lock) manifests+=("$f") ;;
    *) is_non_code "$f" || no ;;
  esac
done <<< "$changed"

# Cargo files may change only together, and only by a version bump.
if (( ${#manifests[@]} > 0 )); then
  (( ${#manifests[@]} == 2 )) || no

  # First `name`/`version` lines of Cargo.toml belong to [package].
  field() { git show "$1:Cargo.toml" | sed -n "s/^$2 = \"\(.*\)\"\$/\1/p" | head -n1; }
  name=$(field "$head" name)
  old=$(field "$base" version)
  new=$(field "$head" version)
  [[ -n "$name" && -n "$old" && -n "$new" && "$old" != "$new" ]] || no
  [[ "$name" == "$(field "$base" name)" ]] || no

  # Apply the version bump to the base files; the result must match head exactly.
  expected_toml=$(git show "$base:Cargo.toml" | sed "0,/^version = \"$old\"\$/s//version = \"$new\"/")
  expected_lock=$(git show "$base:Cargo.lock" | sed "/^name = \"$name\"\$/{n;s/^version = \"$old\"\$/version = \"$new\"/}")
  [[ "$expected_toml" == "$(git show "$head:Cargo.toml")" ]] || no
  [[ "$expected_lock" == "$(git show "$head:Cargo.lock")" ]] || no

  echo "release_only=true"
fi

echo "skip_checks=true"
