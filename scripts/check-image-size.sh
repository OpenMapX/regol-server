#!/usr/bin/env bash
set -euo pipefail

container=$(docker create --platform linux/amd64 "$1")
trap 'docker rm "$container" >/dev/null' EXIT
size=$(docker export "$container" | wc -c)
echo "Uncompressed root filesystem tar is $size bytes"
test "$size" -gt 0
test "$size" -lt 80000000
