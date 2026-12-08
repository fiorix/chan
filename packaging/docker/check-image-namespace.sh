#!/usr/bin/env bash
# Check that the shipped deployment files pull the chan-gateway images from
# the Docker Hub namespace a release publishes them to.
#
# Usage: check-image-namespace.sh <namespace>
#
# packaging/compose/compose.yaml defaults CHAN_IMAGE_PREFIX to <namespace>/
# and the packaging/kube manifests name <namespace>/chan-gateway-*. An
# operator who follows either pulls from there, so a release that pushes
# the images to another namespace must change these files with the
# DOCKERHUB_NAMESPACE variable. Exits 1 naming each line that disagrees.

set -euo pipefail

ns="${1:?usage: check-image-namespace.sh <namespace>}"
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

# Each reference as path:line:prefix, the prefix being what precedes
# chan-gateway- in the image name.
refs() {
    grep -n -o 'CHAN_IMAGE_PREFIX-[^}]*}chan-gateway-' \
        "$repo/packaging/compose/compose.yaml" |
        sed 's|^\([0-9]*\):CHAN_IMAGE_PREFIX-\([^}]*\)}chan-gateway-$|packaging/compose/compose.yaml:\1:\2|'
    local f
    for f in "$repo"/packaging/kube/*.yaml; do
        grep -n -o 'image: [^[:space:]]*chan-gateway-' "$f" |
            sed "s|^\([0-9]*\):image: \(.*\)chan-gateway-\$|packaging/kube/${f##*/}:\1:\2|" || true
    done
}

found=0
mismatched=0
while IFS=: read -r path line prefix; do
    found=$((found + 1))
    if [ "$prefix" != "$ns/" ]; then
        echo "::error file=$path,line=$line::$path:$line pulls chan-gateway images from '$prefix', not the '$ns/' this release publishes to"
        mismatched=$((mismatched + 1))
    fi
done < <(refs)

if [ "$found" -eq 0 ]; then
    echo "::error::found no chan-gateway image reference in packaging/compose or packaging/kube" >&2
    exit 1
fi
if [ "$mismatched" -gt 0 ]; then
    echo "$mismatched of $found chan-gateway image references disagree with DOCKERHUB_NAMESPACE=$ns; change them with the variable" >&2
    exit 1
fi
echo "all $found chan-gateway image references pull from $ns/"
