#!/usr/bin/env bash
set -euo pipefail
archive=$(realpath -- "${1:?Usage: verify-package.sh /path/to/copilot-linux-x64-1.0.129.tgz}")
cd -- "$(dirname -- "$0")/.."
version=$(sed -n 's/^version = "\([0-9.]*\)"[[:space:]]*$/\1/p' Cargo.toml)
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo 'Missing package version.' >&2; exit 1; }
name=HydraFusionCopilot-V$version-linux-x64.tar.gz
cd dist
actual=$(sha256sum "$name")
[[ $actual == "$(cat "$name.sha256")" ]] || { echo 'Checksum mismatch.' >&2; exit 1; }
expected=$(printf '%s\n' ./ ./docs/ ./HydraFusionCopilot ./install-runtime.sh ./LICENSE \
    ./README.md ./CHANGELOG.md ./THIRD_PARTY_NOTICES.md ./THIRD_PARTY_LICENSES.txt \
    ./docs/{COMPATIBILITY,UPSTREAM,FUSION-PROBE,HydraFusionCopilot,RELEASE-V"$version"}.md | sort)
[[ $(tar -tzf "$name" | sort) == "$expected" ]] || { echo 'Unexpected archive contents.' >&2; exit 1; }

stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
app="$stage/Clean Install"
mkdir "$app" "$stage/home"
tar -xzf "$name" -C "$app"
cd "$app"
export HOME="$stage/home" C3_HOME="$stage/state" HYDRA_FUSION_COPILOT_NATIVE="$app/runtime/copilot"
export COPILOT_CLI_AUTO_UPDATE=false
[[ $(./HydraFusionCopilot --version) == "HydraFusionCopilot $version" ]]
./HydraFusionCopilot status
[[ ! -e $C3_HOME/accounts/account-default.bin ]]
if ./install-runtime.sh --archive README.md >"$stage/rejected" 2>&1; then
    echo 'Invalid Runtime archive accepted.' >&2
    exit 1
fi
grep -q 'hash mismatch' "$stage/rejected"
[[ ! -e runtime ]]
./install-runtime.sh --archive "$archive"
./install-runtime.sh --archive "$archive"
./HydraFusionCopilot doctor
./HydraFusionCopilot --provider copilot --version
