#!/bin/bash
set -euo pipefail
umask 077
uid=$1
gid=$2
[[ $uid =~ ^[1-9][0-9]*$ && $gid =~ ^[1-9][0-9]*$ ]]
getent group "$gid" >/dev/null || groupadd -g "$gid" fixture
useradd -u "$uid" -g "$gid" -M -s /usr/sbin/nologin fixture
mkdir -p /run/probe
IFS= read -r secret
test -n "$secret"
printf '%s\n%s\n' "$secret" "$secret" | smbpasswd -D 0 -s -a -c /probe/smb.conf fixture >/dev/null
unset secret
chown -R fixture /run/probe
exec setpriv --reuid "$uid" --regid "$gid" --clear-groups python3 /probe/server.py
