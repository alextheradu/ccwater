#!/usr/bin/env bash

set -euo pipefail
cd "$(dirname "$0")/.."

[[ $# -eq 1 ]] || { echo "usage: $0 patch|minor|major|X.Y.Z" >&2; exit 1; }
[[ -z $(git status --porcelain) ]] || { echo "working tree not clean" >&2; exit 1; }
[[ $(git branch --show-current) == master ]] || { echo "not on master" >&2; exit 1; }

cur=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
IFS=. read -r maj min pat <<<"$cur"
case $1 in
  patch) new="$maj.$min.$((pat + 1))" ;;
  minor) new="$maj.$((min + 1)).0" ;;
  major) new="$((maj + 1)).0.0" ;;
  *) new=$1 ;;
esac
[[ $new =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "bad version: $new" >&2; exit 1; }
git rev-parse -q --verify "refs/tags/v$new" >/dev/null && { echo "tag v$new exists" >&2; exit 1; }

echo "$cur -> $new"
sed -i.bak "1,/^version = /s/^version = \".*\"/version = \"$new\"/" Cargo.toml && rm Cargo.toml.bak
cargo test --quiet # also rewrites Cargo.lock with the new version

git commit -qam "release v$new"
git tag "v$new"
git push --atomic origin master "v$new"
echo "pushed v$new: watch it with  gh run watch"
