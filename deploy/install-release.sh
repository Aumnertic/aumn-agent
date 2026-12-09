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
incoming=''
cleanup() {
    rm -f -- "$archive"
    if [[ -n $incoming ]]; then rm -rf -- "$incoming"; fi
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
version_output=$("$version/aumn-agent" --version)

# Keep the shared installation lock across the final comparison, replacement and checksum.
sudo -n /bin/bash -p -s -- "$digest" "$version/aumn-agent" <<'INSTALL'
set -euo pipefail
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
umask 077
digest=$1
source_file=$2
directory=/usr/local/bin
installed=$directory/aumn-agent
lock=$directory/.aumn-agent-update.lock
install_tmp=''
lock_tmp=''
cleanup() {
    if [[ -n $install_tmp ]]; then rm -f -- "$install_tmp"; fi
    if [[ -n $lock_tmp ]]; then rm -f -- "$lock_tmp"; fi
}
trap cleanup EXIT

fail() {
    printf '%s\n' "$1" >&2
    exit 1
}

for dir in / /usr /usr/local "$directory"; do
    [[ -d $dir && ! -L $dir ]] || fail "不安全的安装目录：$dir"
    read -r uid mode <<< "$(stat -c '%u %a' -- "$dir")"
    [[ $uid == 0 ]] && (( (8#$mode & 022) == 0 )) || fail "不安全的安装目录权限：$dir"
done

if [[ ! -e $lock && ! -L $lock ]]; then
    lock_tmp=$(mktemp -- "$directory/.aumn-agent-lock.XXXXXXXX")
    chown 0:0 -- "$lock_tmp"
    chmod 0600 -- "$lock_tmp"
    ln -- "$lock_tmp" "$lock" 2>/dev/null || true
    rm -f -- "$lock_tmp"
    lock_tmp=''
fi
[[ -f $lock && ! -L $lock ]] || fail "无效的安装锁：$lock"
lock_fields='%u:%g:%a:%h:%d:%i'
lock_stat=$(stat -c "$lock_fields" -- "$lock")
[[ $lock_stat == 0:0:600:1:* ]] || fail "无效的安装锁权限：$lock"
exec {lock_fd}< "$lock"
[[ $(stat -Lc "$lock_fields" -- "/proc/$$/fd/$lock_fd") == "$lock_stat" ]] \
    || fail "安装锁已变更：$lock"
flock -xn "$lock_fd" || fail "安装锁忙：$lock"

verify() {
    local actual
    actual=$(sha256sum < "$1")
    [[ $actual == "$digest  -" ]] || fail "SHA-256 校验失败：$1"
}

if [[ ! -f $installed || -L $installed ]] || ! cmp -s -- "$source_file" "$installed" \
    || [[ $(stat -c '%u:%g:%a:%h' -- "$installed") != 0:0:755:1 ]]; then
    install_tmp=$(mktemp -- "$directory/.aumn-agent-install.XXXXXXXX")
    install -o root -g root -m 0600 -- "$source_file" "$install_tmp"
    verify "$install_tmp"
    chmod 0755 -- "$install_tmp"
    sync -- "$install_tmp"
    mv -Tf -- "$install_tmp" "$installed"
    install_tmp=''
    sync -- "$directory"
fi
verify "$installed"
INSTALL

installed=/usr/local/bin/aumn-agent
printf '%s\n' "$version_output"
printf '已安装 %s\n归档 %s/aumn-agent\nSHA-256 %s\n' "$installed" "$version" "$digest"
