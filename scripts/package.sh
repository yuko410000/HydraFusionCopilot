#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "$0")/.."
target=x86_64-unknown-linux-gnu
[[ $(rustc -vV | sed -n 's/^host: //p') == "$target" ]] || { echo "Requires $target." >&2; exit 1; }
bash scripts/bootstrap.sh --source-only --offline
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$PWD/target"}
export CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=$PWD=."$'\x1f'"--remap-path-prefix=$HOME=~"
cargo rustc --release --locked --offline --target "$target" --bin HydraFusionCopilot -- -Cstrip=symbols
binary=$CARGO_TARGET_DIR/$target/release/HydraFusionCopilot
version=$("$binary" --version)
[[ $version =~ ^HydraFusionCopilot\ ([0-9]+\.[0-9]+\.[0-9]+)$ ]] || { echo 'Invalid version.' >&2; exit 1; }
version=${BASH_REMATCH[1]}
name=HydraFusionCopilot-V$version-linux-x64.tar.gz
mkdir -p dist
stage=$(mktemp -d "$PWD/dist/.linux-stage.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
content=$stage/content
mkdir -p "$content/docs"
install -m 755 "$binary" scripts/install-runtime.sh "$content/"
install -m 644 README.md CHANGELOG.md LICENSE THIRD_PARTY_NOTICES.md "$content/"
install -m 644 docs/{COMPATIBILITY,UPSTREAM,FUSION-PROBE,HydraFusionCopilot,RELEASE-V"$version"}.md "$content/docs/"
node scripts/notices.mjs "$target" "$content/THIRD_PARTY_LICENSES.txt"
tar --owner=0 --group=0 --mode='u+rwX,go+rX,go-w' -czf "$stage/$name" -C "$content" .
(cd "$stage" && sha256sum "$name" > "$name.sha256")
mv -- "$stage/$name" "$stage/$name.sha256" dist/
cat "dist/$name.sha256"
