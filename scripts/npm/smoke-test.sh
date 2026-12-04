#!/bin/sh
# Installs the packed main package and one platform package into clean projects with npm
# and pnpm, and runs adc. Usage: smoke-test.sh <directory with the .tgz files> <version> <platform key>
set -eu

TGZ=$(cd "$1" && pwd)
VERSION=$2
KEY=$3
MAIN="$TGZ/api7-adc-$VERSION.tgz"
PLATFORM="$TGZ/api7-adc.$KEY-$VERSION.tgz"
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

# Whether bin/adc is still the Node.js launcher or the native binary.
kind() {
  if grep -q spawnSync "$1/node_modules/@api7/adc/bin/adc"; then echo launcher; else echo native; fi
}

# check <name> <expected kind> <install command...>, run inside a new project.
check() {
  name=$1
  expected=$2
  shift 2
  dir="$WORK/$name"
  mkdir -p "$dir"
  echo '{"name":"smoke","version":"1.0.0"}' > "$dir/package.json"
  (cd "$dir" && "$@" > "$dir/install.log" 2>&1) || { cat "$dir/install.log"; echo "FAIL $name: install"; exit 1; }
  actual=$(kind "$dir")
  [ "$actual" = "$expected" ] || { echo "FAIL $name: bin/adc is the $actual, expected the $expected"; exit 1; }
  "$dir/node_modules/.bin/adc" --version || { echo "FAIL $name: adc --version"; exit 1; }
  echo "ok   $name ($actual)"
}

check npm native npm install "$MAIN" "$PLATFORM"
check npm-ignore-scripts launcher npm install --ignore-scripts "$MAIN" "$PLATFORM"
# pnpm blocks dependency build scripts by default, so it keeps the launcher.
check pnpm-10 launcher npx --yes pnpm@10 add "$MAIN" "$PLATFORM"
