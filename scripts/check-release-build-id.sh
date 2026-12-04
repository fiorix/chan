#!/usr/bin/env bash
# Read the packaged executable's own identity, including the desktop build script's stamp.
set -euo pipefail
if [ "$#" -ne 3 ]; then
    echo 'usage: check-release-build-id.sh VERSION PROGRAM EXECUTABLE' >&2
    exit 2
fi
version=$1 program=$2 executable=$3
case "$program" in chan | chan-desktop) ;; *) echo "unknown program: $program" >&2; exit 2 ;; esac
if ! revision=$(git rev-parse --short=12 HEAD); then
    echo 'release build id: cannot read the source revision' >&2
    exit 1
fi
revision=${revision%$'\r'}
if ! output=$("$executable" --version); then
    echo "release build id: $program --version failed" >&2
    exit 1
fi
output=${output%$'\r'}
expected="$program $version (build git-$revision)"
if [ "$output" != "$expected" ]; then
    printf 'release build id: expected %s, got %s\n' "$expected" "$output" >&2
    exit 1
fi
printf 'release build id: PASS %s\n' "$output"
