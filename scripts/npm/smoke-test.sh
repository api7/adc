#!/bin/sh
# Installs the packed main package and one platform package with npm and pnpm, locally and
# globally, and runs adc. Works on Linux, macOS, Alpine and Git Bash on Windows.
# Usage: smoke-test.sh <directory with the .tgz files> <version> <platform key>
set -eu

# Git Bash paths such as /d/a must become D:/a before they reach npm.
winpath() {
  (cd "$1" && { pwd -W 2> /dev/null || pwd; })
}

TGZ=$(winpath "$1")
VERSION=$2
KEY=$3
MAIN="$TGZ/api7-adc-$VERSION.tgz"
PLATFORM="$TGZ/api7-adc.$KEY-$VERSION.tgz"
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
WORKW=$(winpath "$WORK")

# install.js leaves the launcher alone on Windows, everywhere else it installs the binary.
case "$(uname -s)" in
  MINGW* | MSYS* | CYGWIN*)
    NATIVE=launcher
    WINDOWS=1
    ;;
  *)
    NATIVE=native
    WINDOWS=0
    ;;
esac

# Whether bin/adc of the package in <node_modules> is the Node.js launcher or the binary.
kind() {
  if grep -q spawnSync "$1/@api7/adc/bin/adc"; then echo launcher; else echo native; fi
}

# check <name> <expected kind> <node_modules> <adc command> <install command...>
# The install command runs in a new project directory.
check() {
  name=$1
  expected=$2
  modules=$3
  adc=$4
  shift 4
  dir="$WORK/$name"
  mkdir -p "$dir"
  echo '{"name":"smoke","version":"1.0.0"}' > "$dir/package.json"
  (cd "$dir" && "$@" > "$dir/install.log" 2>&1) || { cat "$dir/install.log"; echo "FAIL $name: install"; exit 1; }
  actual=$(kind "$modules")
  [ "$actual" = "$expected" ] || { echo "FAIL $name: bin/adc is the $actual, expected the $expected"; exit 1; }
  "$adc" --version || { echo "FAIL $name: adc --version"; exit 1; }
  echo "ok   $name ($actual)"
}

local_modules() { echo "$WORK/$1/node_modules"; }
local_adc() { echo "$WORK/$1/node_modules/.bin/adc"; }

check npm "$NATIVE" "$(local_modules npm)" "$(local_adc npm)" npm install "$MAIN" "$PLATFORM"
check npm-ignore-scripts launcher "$(local_modules npm-ignore-scripts)" "$(local_adc npm-ignore-scripts)" npm install --ignore-scripts "$MAIN" "$PLATFORM"
# pnpm blocks dependency build scripts by default, so it keeps the launcher.
check pnpm-10 launcher "$(local_modules pnpm-10)" "$(local_adc pnpm-10)" npx --yes pnpm@10 add "$MAIN" "$PLATFORM"

# A global install puts the packages under the prefix, and the shims in its bin directory
# (the prefix itself on Windows).
if [ "$WINDOWS" = 1 ]; then
  GLOBAL_MODULES="$WORK/global/node_modules"
  GLOBAL_ADC="$WORK/global/adc"
else
  GLOBAL_MODULES="$WORK/global/lib/node_modules"
  GLOBAL_ADC="$WORK/global/bin/adc"
fi
check npm-global "$NATIVE" "$GLOBAL_MODULES" "$GLOBAL_ADC" npm install --global --prefix "$WORKW/global" "$MAIN" "$PLATFORM"
