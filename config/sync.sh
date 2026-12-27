#!/bin/sh
set -eu
host=${1-nas}
case "$host" in local|[!a-zA-Z0-9]*|*[!a-zA-Z0-9_.@-]*|*.) echo 'invalid SSH host' >&2; exit 2;; esac
base="${HOME:?}/.config/fs/machines"
[ ! -L "$base" ] && [ ! -L "$base/$host" ] || exit 2
mkdir -p "$base"
exec rsync -rc --rsync-path=/usr/bin/rsync --delay-updates -e 'ssh -o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=10' \
    --exclude='*/' --exclude='.*' --exclude='stats.db' --include='*.db' --exclude='*' \
    "$host:.config/fs/local/" "$base/$host/"
