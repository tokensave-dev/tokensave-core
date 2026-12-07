#!/usr/bin/env bash
# Prints `version_only=true` when the only change between two commits is the
# root package's version in Cargo.toml and its entry in Cargo.lock, else
# `version_only=false`. Usage: version-only.sh <base> <head>
set -euo pipefail

base=${1:-}
head=${2:-HEAD}

no() { echo "version_only=false"; exit 0; }

# A push that creates a branch has an all-zero `before` SHA.
[[ -n "$base" && ! "$base" =~ ^0+$ ]] || no
git cat-file -e "$base^{commit}" 2>/dev/null || no
base=$(git merge-base "$base" "$head") || no

changed=$(git diff --name-only "$base" "$head" | sort)
[[ "$changed" == $'Cargo.lock\nCargo.toml' ]] || no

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

echo "version_only=true"
