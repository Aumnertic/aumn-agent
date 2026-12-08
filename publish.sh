#!/usr/bin/env bash
set -euo pipefail

usage() {
    echo '用法：./publish.sh'
    echo '构建 Linux x86_64 musl release，通过 Rex 发布到东京 gcp 的 /usr/local/bin/aumn-agent。'
}
if (( $# )); then
    if (( $# == 1 )) && [[ $1 == --help || $1 == -h ]]; then usage; exit 0; fi
    usage >&2
    exit 2
fi

cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
rex=${REX_BIN:-rex}
if [[ -z ${REX_BIN:-} ]] && ! command -v rex >/dev/null; then
    rex='/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex'
fi
if ! command -v "$rex" >/dev/null; then
    echo '找不到 Rex CLI，请将 rex 加入 PATH 或设置 REX_BIN。' >&2
    exit 1
fi
remote=("$rex" -S gcp)
target=x86_64-unknown-linux-musl
export CC_x86_64_unknown_linux_musl="$PWD/deploy/zig-musl-cc"
export AR_x86_64_unknown_linux_musl='zig ar'
# Keep Zig's undefined-behavior checks without a separate UBSan runtime at link time.
export CFLAGS_x86_64_unknown_linux_musl="${CFLAGS_x86_64_unknown_linux_musl:+$CFLAGS_x86_64_unknown_linux_musl }-fsanitize-trap=undefined"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
cargo build --locked --release --target "$target" --bin aumn-agent
target_dir=$(cargo metadata --locked --format-version 1 --no-deps | jq -er .target_directory)
binary="$target_dir/$target/release/aumn-agent"
format=$(LC_ALL=C file -b "$binary")
if [[ $format != *"ELF 64-bit"*"x86-64"*static* ]]; then
    printf '构建产物格式异常：%s\n' "$format" >&2
    exit 1
fi

umask 077
work=$(mktemp -d "${TMPDIR:-/tmp}/aumn-agent-publish.XXXXXXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
archive=".${work##*/}.gz"
gzip -3nc "$binary" > "$work/$archive"
# Hash the exact snapshot being transferred, even if another build replaces the binary.
digest=$(gzip -dc "$work/$archive" | shasum -a 256 | awk '{print $1}')
printf '上传 %s\nSHA-256 %s\n' "$binary" "$digest"
"${remote[@]}" cp -s tokyo "$work/$archive" ":$archive"

status=0
"${remote[@]}" run -s tokyo --label 'Publish aumn-agent' --focus=false \
    --keep-open --wait --json --shell=none -- /bin/bash -c \
    "$(<deploy/install-release.sh)" install-release "$digest" "$archive" > "$work/run.json" || status=$?
if [[ -s $work/run.json ]]; then
    block=$(jq -er '.block_ids[0]' "$work/run.json")
    window=$(jq -er '.window_id' "$work/run.json")
    "${remote[@]}" capture -b "$block" --trim --unwrap
    if (( status == 0 )); then
        "${remote[@]}" window close -s tokyo "$window" >/dev/null
    fi
elif (( status == 0 )); then
    echo 'Rex 未返回安装结果。' >&2
    exit 1
fi
exit "$status"
