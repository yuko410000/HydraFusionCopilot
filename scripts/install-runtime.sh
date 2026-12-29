#!/usr/bin/env bash
set -euo pipefail

target="$(cd -- "$(dirname -- "$0")" && pwd)/runtime"
archive=
while (($#)); do
    case "$1" in
        --destination) target=${2:?Missing destination} ;;
        --archive) archive=${2:?Missing archive} ;;
        *) echo 'Usage: install-runtime.sh [--destination DIR] [--archive FILE]' >&2; exit 2 ;;
    esac
    shift 2
done
[[ $(uname -sm) == 'Linux x86_64' ]] || { echo 'Linux x64 required.' >&2; exit 1; }
version=1.0.129
archive_hash=d4b70314bcdf91c2118462b89f268f2da0128dbdbc4c7c2577e43564b2e28552f5a24d408d1934cbb051cef56f69e7d09ddd670d30326c0baaffafd71aac3c47
binary_hash=d1eadd609a339dfd7131a677b375885dee1eeedf27fffe93c06a40d1db0a5bb3

verify() {
    [[ -f "$1/copilot" && -x "$1/copilot" && ! -L "$1/copilot" ]] &&
        [[ $(sha256sum < "$1/copilot") == "$binary_hash  -" ]]
}
if [[ -e $target || -L $target ]]; then
    if [[ ! -L $target ]] && verify "$target"; then
        echo "Verified official Copilot runtime $version."
        exit 0
    fi
    echo "Refusing to overwrite $target." >&2
    exit 1
fi
parent=$(dirname -- "$target")
mkdir -p -- "$parent"
stage=$(mktemp -d -- "$parent/.runtime-stage.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
if [[ -n $archive ]]; then
    [[ -f $archive ]] || { echo 'Expected a local Runtime archive.' >&2; exit 1; }
    cp -- "$archive" "$stage/runtime.tgz"
else
    curl --fail --show-error --location --proto '=https' --max-time 240 \
        "https://registry.npmjs.org/@github/copilot-linux-x64/-/copilot-linux-x64-$version.tgz" \
        -o "$stage/runtime.tgz"
fi
[[ $(sha512sum < "$stage/runtime.tgz") == "$archive_hash  -" ]] || { echo 'Runtime archive hash mismatch.' >&2; exit 1; }
tar --no-same-owner -xzf "$stage/runtime.tgz" -C "$stage"
verify "$stage/package" || { echo 'Runtime executable hash or permissions mismatch.' >&2; exit 1; }
mv -Tn -- "$stage/package" "$target"
[[ ! -e $stage/package ]] || { echo "Refusing to overwrite $target." >&2; exit 1; }
echo "Installed and verified Copilot runtime $version into $target."
