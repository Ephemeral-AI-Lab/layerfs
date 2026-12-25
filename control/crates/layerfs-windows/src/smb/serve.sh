#!/bin/bash
# The root phase provisions disposable identities. Only the unprivileged
# owner of the FUSE mount serves files. No other path is shared.
set -euo pipefail
umask 077
uid=$1
gid=$2
[[ $uid =~ ^[1-9][0-9]*$ && $gid =~ ^[1-9][0-9]*$ ]]
getent group "$gid" >/dev/null || groupadd -g "$gid" lfsowner
useradd -u "$uid" -g "$gid" -M -s /usr/sbin/nologin lfsowner
cp /runtime/smb.conf /run/lfs/smb.conf
IFS= read -r tag
[[ $tag =~ ^[0-9a-f]{32}$ ]]
IFS= read -r sensitive
[[ $sensitive = yes || $sensitive = no ]]
echo "    case sensitive = $sensitive" >>/run/lfs/smb.conf
mode=$3
[[ $mode = share || $mode = nt ]]
declare -A sid
for role in owner reader writer; do
    IFS= read -r "sid[$role]"
done
if [[ $mode = nt ]]; then
    [[ ${sid[owner]} =~ ^S-1-5-21-([0-9]+-){3}[0-9]+$ ]]
    domain=${sid[owner]%-*}
    cat >> /run/lfs/smb.conf <<'EOF'
    vfs objects = acl_xattr
    acl_xattr:security_acl_name = user.layerfs.smb
    acl_xattr:ignore system acls = yes
    acl_xattr:default acl style = everyone
EOF
    net -s /run/lfs/smb.conf setlocalsid "$domain" >/dev/null
fi
for role in owner reader writer; do
    IFS= read -r secret
    [[ $role != owner && $secret = - ]] && continue
    [[ $secret =~ ^[A-F0-9]{48}$ ]]
    account=lfs$role
    if [[ $role != owner ]]; then
        useradd -M -s /usr/sbin/nologin "$account"
    fi
    printf '%s\n%s\n' "$secret" "$secret" | smbpasswd -D 0 -s -a -c /run/lfs/smb.conf "$account" >/dev/null
    unset secret
    readonly_share=no
    [[ $role = reader ]] && readonly_share=yes
    cat >>/run/lfs/smb.conf <<EOF
[lfs-$tag-$role]
    path = /vol/work
    valid users = $account
    read only = $readonly_share
    browseable = no
EOF
    if [[ $mode = share ]]; then
        echo '    force user = lfsowner' >>/run/lfs/smb.conf
    else
        # Keep the authenticated NT token distinct. The Unix process still
        # runs without privilege as the sole FUSE mount owner.
        [[ ${sid[$role]%-*} = "$domain" && ${sid[$role]##*-} =~ ^[0-9]+$ ]]
        pdbedit -s /run/lfs/smb.conf -u "$account" -U "${sid[$role]}" >/dev/null
        if [[ $role != owner ]]; then
            rights=CHANGE
            [[ $role = reader ]] && rights=READ
            sharesec -s /run/lfs/smb.conf "lfs-$tag-$role" -R "S-1-1-0:ALLOWED/0x0/$rights" >/dev/null
        fi
    fi
done
chown -R lfsowner /run/lfs
exec setpriv --reuid "$uid" --regid "$gid" --clear-groups python3 /runtime/server.py
