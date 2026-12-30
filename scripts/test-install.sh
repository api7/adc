#!/bin/bash
# Runs install.sh in throwaway Alpine and Debian containers with stubbed curl and uname, and checks which
# archive it requests and how it reports failures. Needs docker. Nothing is downloaded from GitHub.

set -u

here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/shim"

# FAKE_CURL_FAIL is "all" to fail every download, or "musl" to fail only musl archives.
cat > "$work/shim/curl" <<'EOF'
#!/bin/sh
echo "$@" >> /tmp/curl.log
case "$FAKE_CURL_FAIL" in
  all) exit 22 ;;
  musl) case "$*" in *linux_musl*) exit 22 ;; esac ;;
esac
out=""
while [ $# -gt 0 ]; do
  [ "$1" = "-o" ] && out="$2"
  shift
done
if [ -n "$out" ]; then
  dir=$(mktemp -d)
  printf '#!/bin/sh\n' > "$dir/adc"
  chmod +x "$dir/adc"
  touch "$dir/LICENSE" "$dir/THIRD_PARTY_LICENSES"
  tar -czf "$out" -C "$dir" adc LICENSE THIRD_PARTY_LICENSES
fi
EOF
cat > "$work/shim/uname" <<'EOF'
#!/bin/sh
case "$1" in
  -m) echo "$FAKE_UNAME_M" ;;
  *) echo "$FAKE_UNAME_S" ;;
esac
EOF
chmod +x "$work/shim/curl" "$work/shim/uname"

base="https://github.com/api7/adc/releases/download/v0.32.0"
musl_pkg="apt-get update -qq >/dev/null; apt-get install -y -qq musl >/dev/null;"
gcompat="apk add -q gcompat >/dev/null;"
failures=0

# run_case <name> <image> <uname -m> <uname -s> <expected archive> <expected exit> <setup> <curl failure mode>
# The setup commands run first and must all succeed, otherwise a case could pass on the wrong system.
# The expected archive is the last one requested. The script starts with a stale adc.tar.gz in its working
# directory. Failing cases run in a directory whose name has a space, to check that the cleanup quotes the path.
run_case() {
  local name=$1 image=$2 machine=$3 system=$4 expected=$5 status=$6 setup=$7 fail=$8
  local out dir="/work"
  [ "$status" != 0 ] && dir="/work dir"
  out=$(docker run --rm -e FAKE_UNAME_M="$machine" -e FAKE_UNAME_S="$system" -e FAKE_CURL_FAIL="$fail" \
    -v "$work/shim:/shim:ro" -v "$here:/scripts:ro" "$image" sh -c "
      set -e
      $setup
      echo SETUP_OK
      set +e
      mkdir -p /out '$dir' && cd '$dir' && : > adc.tar.gz
      PATH=/shim:\$PATH ADC_VERSION=0.32.0 ADC_DIR=/out sh /scripts/install.sh > /tmp/install.log 2>&1
      echo \"EXIT=\$?\"
      echo \"REQUESTED=\$(grep -o 'https[^ ]*' /tmp/curl.log | tail -n 1)\"
      [ -e adc.tar.gz ] && echo LEFTOVER
      echo '--- install.sh output ---'
      cat /tmp/install.log
    " 2>&1)
  local problems=""
  grep -qx SETUP_OK <<< "$out" || problems+=" setup failed;"
  grep -qx "EXIT=$status" <<< "$out" || problems+=" exit status is not $status;"
  grep -qx "REQUESTED=$base/$expected" <<< "$out" || problems+=" last request is not $expected;"
  if [ "$status" = 0 ]; then
    grep -q 'ADC installed successfully' <<< "$out" || problems+=" no success message;"
  else
    grep -qx LEFTOVER <<< "$out" && problems+=" adc.tar.gz left behind;"
    sed -n '/^--- install.sh output ---$/,$p' <<< "$out" | grep -q "Error downloading $expected from $base/$expected" \
      || problems+=" error does not name the file and URL;"
  fi
  if [ -z "$problems" ]; then
    echo "PASS $name"
  else
    echo "FAIL $name:$problems"
    echo "$out" | sed 's/^/    /'
    failures=$((failures + 1))
  fi
}

run_case "debian amd64"                              debian:12   x86_64  Linux  adc_0.32.0_linux_amd64.tar.gz       0 ""          ""
run_case "debian arm64 (aarch64)"                    debian:12   aarch64 Linux  adc_0.32.0_linux_arm64.tar.gz       0 ""          ""
run_case "debian arm64 (arm64)"                      debian:12   arm64   Linux  adc_0.32.0_linux_arm64.tar.gz       0 ""          ""
run_case "macos arm64"                               debian:12   arm64   Darwin adc_0.32.0_darwin_arm64.tar.gz      0 ""          ""
run_case "alpine amd64"                              alpine:3.23 x86_64  Linux  adc_0.32.0_linux_musl_amd64.tar.gz  0 ""          ""
run_case "alpine arm64"                              alpine:3.23 aarch64 Linux  adc_0.32.0_linux_musl_arm64.tar.gz  0 ""          ""
run_case "alpine without ldd"                        alpine:3.23 x86_64  Linux  adc_0.32.0_linux_musl_amd64.tar.gz  0 "rm -f /usr/bin/ldd;" ""
run_case "alpine with gcompat"                       alpine:3.23 x86_64  Linux  adc_0.32.0_linux_musl_amd64.tar.gz  0 "$gcompat"  ""
run_case "debian with musl installed"                debian:12   x86_64  Linux  adc_0.32.0_linux_amd64.tar.gz       0 "$musl_pkg" ""
run_case "debian with musl installed, no ldd"        debian:12   x86_64  Linux  adc_0.32.0_linux_amd64.tar.gz       0 "$musl_pkg rm -f /usr/bin/ldd;" ""
run_case "alpine with gcompat, no musl archive"      alpine:3.23 x86_64  Linux  adc_0.32.0_linux_amd64.tar.gz       0 "$gcompat"  musl
run_case "alpine, no musl archive"                   alpine:3.23 x86_64  Linux  adc_0.32.0_linux_musl_amd64.tar.gz  1 ""          musl
run_case "debian, missing download"                  debian:12   x86_64  Linux  adc_0.32.0_linux_amd64.tar.gz       1 ""          all
run_case "debian, unknown architecture"              debian:12   riscv64 Linux  adc_0.32.0_linux_riscv64.tar.gz     1 ""          all

if [ "$failures" -ne 0 ]; then
  echo "$failures case(s) failed"
  exit 1
fi
echo "all cases passed"
