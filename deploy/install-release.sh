#!/usr/bin/env bash
# Run on the Linux host by publish.sh. Only the final executable needs root privileges.
set -euo pipefail
umask 077
digest=${1:?missing SHA-256}
upload=${2:?missing archive name}
if [[ ! $digest =~ ^[0-9a-f]{64}$ || ! $upload =~ ^\.aumn-agent-publish\.[a-zA-Z0-9]+\.gz$ ]]; then
    echo '无效的 release 校验值或上传文件名。' >&2
    exit 2
fi
archive="$HOME/$upload"
releases="$HOME/releases/aumn-agent"
version="$releases/${digest:0:16}"
installed=/usr/local/bin/aumn-agent
incoming=''
install_tmp=''
cleanup() {
    rm -f -- "$archive"
    if [[ -n $incoming ]]; then rm -rf -- "$incoming"; fi
    if [[ -n $install_tmp ]]; then sudo -n rm -f -- "$install_tmp"; fi
}
trap cleanup EXIT

verify() {
    printf '%s  %s\n' "$digest" "$1" | sha256sum --check --status || {
        printf 'SHA-256 校验失败：%s\n' "$1" >&2
        return 1
    }
}

mkdir -p -- "$releases"
exec 9>"$releases/.publish.lock"
flock -x 9
incoming=$(mktemp -d -- "$releases/.incoming.XXXXXXXX")
gzip -dc -- "$archive" > "$incoming/aumn-agent"
verify "$incoming/aumn-agent"
chmod 0755 -- "$incoming/aumn-agent"
"$incoming/aumn-agent" --help >/dev/null

if [[ -e $version || -L $version ]]; then
    verify "$version/aumn-agent"
else
    mv -T -- "$incoming" "$version"
    incoming=''
fi
if [[ ! -f $installed || -L $installed ]] || ! cmp -s -- "$version/aumn-agent" "$installed" \
    || [[ $(stat -c '%u:%g:%a' -- "$installed") != 0:0:755 ]]; then
    install_tmp=$(sudo -n mktemp -- /usr/local/bin/.aumn-agent-install.XXXXXXXX)
    sudo -n install -o root -g root -m 0755 -- "$version/aumn-agent" "$install_tmp"
    verify "$install_tmp"
    sudo -n mv -Tf -- "$install_tmp" "$installed"
    install_tmp=''
fi
verify "$installed"
"$installed" --version
printf '已安装 %s\n归档 %s/aumn-agent\nSHA-256 %s\n' "$installed" "$version" "$digest"
