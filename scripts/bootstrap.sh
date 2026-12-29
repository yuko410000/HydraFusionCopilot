#!/usr/bin/env bash
set -euo pipefail

root=$(cd -- "$(dirname -- "$0")/.." && pwd)
offline=false
source_only=false
archive=()
while (($#)); do
    case "$1" in
        --offline) offline=true ;;
        --source-only) source_only=true ;;
        --runtime-archive) archive=(--archive "${2:?Missing archive}"); shift ;;
        *) echo 'Usage: bootstrap.sh [--offline] [--source-only] [--runtime-archive FILE]' >&2; exit 2 ;;
    esac
    shift
done

fail() { echo "$*" >&2; exit 1; }
mkdir -p "$root/upstream"
verify_source() {
    local name=$1 origin=$2 tag=$3 commit=$4 patch=$root/patches/$5
    local dir=$root/upstream/$name status expected='' file hash
    shift 5
    if [[ ! -e $dir ]]; then
        if $offline; then fail "Missing $name checkout."; fi
        git clone --depth=1 --single-branch --branch "$tag" "$origin" "$dir"
    fi
    local git_cmd=(git -C "$dir")
    # Windows Git 检出的源码可能保留 CRLF，按同样规则校验 Git 对象。
    if [[ $dir == /mnt/?/* ]]; then git_cmd+=(-c core.autocrlf=true); fi
    [[ -e $dir/.git && $("${git_cmd[@]}" rev-parse HEAD) == "$commit" ]] ||
        fail "Unexpected $name revision. Existing files left unchanged."
    status=$("${git_cmd[@]}" status --porcelain --untracked-files=all)
    if [[ -z $status ]]; then
        [[ ! -L $root/upstream && ! -L $dir ]] || fail "Refusing to patch a shared $name checkout."
        "${git_cmd[@]}" apply --check "$patch"
        "${git_cmd[@]}" apply "$patch"
        status=$("${git_cmd[@]}" status --porcelain --untracked-files=all)
    fi
    while (($#)); do
        file=$1 hash=$2
        [[ $("${git_cmd[@]}" hash-object --path="$file" -- "$file") == "$hash" ]] ||
            fail "Unexpected changes to $name/$file."
        expected+=" M $file"$'\n'
        shift 2
    done
    [[ $status == "${expected%$'\n'}" ]] || fail "Unexpected $name source changes."
    echo "Verified $name $tag at $commit"
}

verify_source codex https://github.com/openai/codex.git rust-v0.180.0 \
    cc8ab2ea5654c15673ca3095fee461c88429a0c3 codex-copilot-stream.patch \
    codex-rs/codex-api/src/endpoint/responses.rs c0d942603ccf05940725a2817a3e69e5afa6af67 \
    codex-rs/codex-api/src/endpoint/responses_websocket.rs e95d87e041af03fe8778b4986df4000f600f968f \
    codex-rs/codex-client/src/sse.rs 8317e17c953e5c5ca02d57f6e500dd2b4bf5bc75
verify_source copilot-sdk https://github.com/microsoft/copilot-sdk.git v2.0.16 \
    14faabdd6c979854d1302eb4468a48efbfb810c4 copilot-stream-handler.patch \
    rust/src/lib.rs 8e071e7e1e3ed12dd614945c6085e192d5997745
if ! $source_only; then
    runtime=$root/.tools/copilot-linux-x64
    if $offline && [[ ${#archive[@]} == 0 && ! -d $runtime ]]; then
        fail 'Offline setup requires --runtime-archive or the verified runtime.'
    fi
    bash "$root/scripts/install-runtime.sh" --destination "$runtime" "${archive[@]}"
fi
