#!/usr/bin/env bash
# Exercise the release verifier with a real source revision and controlled executable output.
set -euo pipefail
scripts=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
checker=${1:-$scripts/check-release-build-id.sh}
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
git -C "$scratch" init -q
git -C "$scratch" -c user.name=Test -c user.email=test@example.invalid -c commit.gpgsign=false commit --allow-empty -qm fixture
revision=$(git -C "$scratch" rev-parse --short=12 HEAD)
cat >"$scratch/program" <<'SH'
#!/usr/bin/env bash
test "$#" -eq 1 && test "$1" = --version || exit 2
printf '%s\n' "$TEST_VERSION_OUTPUT"
exit "$TEST_VERSION_EXIT"
SH
chmod +x "$scratch/program"
cd "$scratch"
check() {
    local want=$1 label=$2 program=$3 value=$4 result=0
    TEST_VERSION_OUTPUT="$value" TEST_VERSION_EXIT="${5:-0}" bash "$checker" 1.2.3 "$program" "$scratch/program" >"$scratch/result" 2>&1 || result=$?
    if [ "$result" -ne "$want" ]; then
        printf 'FAIL %s: expected exit %s, got %s\n' "$label" "$want" "$result" >&2
        cat "$scratch/result" >&2
        exit 1
    fi
    printf 'PASS %s\n' "$label"
}
for program in chan chan-desktop; do
    clean="$program 1.2.3 (build git-$revision)"
    check 0 "$program clean" "$program" "$clean"
    check 0 "$program CRLF" "$program" "$clean"$'\r'
    check 1 "$program dirty" "$program" "$program 1.2.3 (build git-$revision-dirty)"
    check 1 "$program unknown" "$program" "$program 1.2.3 (build unknown)"
    check 1 "$program wrong revision" "$program" "$program 1.2.3 (build git-000000000000)"
    check 1 "$program wrong version" "$program" "$program 1.2.4 (build git-$revision)"
    check 1 "$program missing output" "$program" ''
    check 1 "$program additional output" "$program" "$clean"$'\nunexpected'
    check 1 "$program failed executable" "$program" "$clean" 7
done
check 1 'chan-desktop identity for chan' chan "chan-desktop 1.2.3 (build git-$revision)"
check 1 'chan identity for chan-desktop' chan-desktop "chan 1.2.3 (build git-$revision)"
check 2 'unknown program' unknown "chan 1.2.3 (build git-$revision)"
result=0
bash "$checker" 1.2.3 chan >"$scratch/result" 2>&1 || result=$?
if [ "$result" -ne 2 ]; then
    echo 'FAIL missing executable argument was not rejected with usage status' >&2
    exit 1
fi
echo 'PASS missing executable argument'
mkdir "$scratch/not-a-repository"
cd "$scratch/not-a-repository"
# A separate Git ceiling makes the parent fixture unavailable to the verifier.
if GIT_CEILING_DIRECTORIES="$scratch" TEST_VERSION_OUTPUT="chan 1.2.3 (build git-$revision)" TEST_VERSION_EXIT=0 bash "$checker" 1.2.3 chan "$scratch/program" >"$scratch/result" 2>&1; then
    echo 'FAIL missing source revision was accepted' >&2
    exit 1
fi
echo 'PASS missing source revision'
