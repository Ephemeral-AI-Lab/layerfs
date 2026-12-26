#!/bin/sh
# Install a LayerFS GitHub release. Keep all work private until the CLI runs.
set -eu
export LC_ALL=C

die() {
    printf 'layerfs install: %s\n' "$*" >&2
    exit 1
}

usage() {
    cat <<'EOF'
Usage: sh install.sh [options]
  --version TAG     Install this release (default: newest nightly prerelease)
  --bundle ARCH     Linux bundle: auto (host CPU), x86_64, aarch64, or none
  --no-bundle       Same as --bundle none
  --prefix DIR      Release directory (default: ~/.local/share/layerfs)
  --repo OWNER/REPO Trusted GitHub repository (default: Ephemeral-AI-Lab/layerfs)
  --uninstall       Remove managed releases and ~/.local/bin/layerfs, keeping data
  --help            Show this help
EOF
}

download() {
    curl -q -fsSL --proto '=https' --connect-timeout 20 --speed-limit 1 --speed-time 60 \
        -o "$2" "$1" </dev/null || die "could not download $1 (does this release have prebuilt assets?)"
}

# GitHub's /latest excludes prereleases. Read only top-level release fields.
# Consume quoted strings whole so notes and nested assets cannot supply keys.
nightly() {
    page=1
    while :; do
        download "https://api.github.com/repos/$repo/releases?per_page=10&page=$page" "$tmp/page"
        result=$(awk '
            {
                gsub(/\\./, "_")
                while (match($0, /"[^"]*"|[{}]|true|false/)) {
                    token = substr($0, RSTART, RLENGTH)
                    $0 = substr($0, RSTART + RLENGTH)
                    if (token == "{") {
                        if (++depth == 1) { count++; tag = key = ""; pre = draft = 0 }
                    } else if (token == "}") {
                        if (--depth == 0 && pre && !draft && tag > latest) latest = tag
                    } else if (depth == 1) {
                        if (key == "\"tag_name\"" && token ~ /^"nightly-[a-zA-Z0-9._-]+"$/)
                            tag = substr(token, 2, length(token)-2)
                        if (key == "\"prerelease\"") pre = token == "true"
                        if (key == "\"draft\"") draft = token == "true"
                        key = token
                    }
                }
            }
            END { print latest ? latest : (count == 10 ? "more" : "") }
        ' "$tmp/page")
        case $result in
            more) page=$((page + 1)) ;;
            '') die "no published nightly prerelease in $repo" ;;
            *) tag=$result; return ;;
        esac
    done
}

fetch_archive() {
    expected=$(awk -v file="$1" '$2 == file || $2 == "*" file {print $1}' "$tmp/SHA256SUMS")
    [ "${#expected}" = 64 ] || die "missing or ambiguous SHA256 for $1"
    printf 'Downloading %s\n' "$1"
    download "$base/$1" "$tmp/$1"
    if command -v sha256sum >/dev/null 2>&1; then
        digest=$(sha256sum < "$tmp/$1")
    elif command -v shasum >/dev/null 2>&1; then
        digest=$(shasum -a 256 < "$tmp/$1")
    else
        die 'install sha256sum or shasum first'
    fi
    [ "${digest%% *}" = "$expected" ] || die "SHA256 mismatch for $1"
}

# A tag points at a private, complete generation. Reinstalling the same tag
# with a different bundle must also be a single rename, even on macOS.
replace_link() {
    ln -s "$1" "$tmp/link"
    case $os in
        darwin) mv -fh "$tmp/link" "$2" ;;
        linux)  mv -fT "$tmp/link" "$2" ;;
    esac
}

managed() {
    [ -L "$1" ] || return 1
    dest=$(readlink "$1") || return 1
    case $dest in
        */*) return 1 ;;
        .layerfs.????????) ;;
        *) return 1 ;;
    esac
    [ ! -L "$releases/$dest" ] && [ -f "$1/.layerfs-install" ] &&
        [ "$(cat "$1/.layerfs-install")" = "${1##*/}" ]
}

uninstall() {
    if [ "$(readlink "$cli" 2>/dev/null || :)" = "$current/bin/layerfs" ]; then
        rm "$cli"
    fi
    if [ -L "$current" ]; then
        rm "$current"
    fi
    for release in "$releases"/*; do
        if managed "$release"; then
            rm "$release"
            rm -rf "${releases:?}/${dest:?}"
        fi
    done
    rmdir "$releases" 2>/dev/null || :
    printf 'Removed LayerFS from %s. Your home and Stores are unchanged.\n' "$prefix"
}

cleanup() {
    if [ -n "$stage" ] && [ "$(readlink "$releases/$tag" 2>/dev/null || :)" != "${stage##*/}" ]; then
        rm -rf "$stage"
    fi
    rm -rf "$tmp"
}

diagnostics() {
    printf 'Installed %s at %s (Linux bundle: %s).\n' "$tag" "$cli" "$bundle"
    found=$(command -v layerfs || :)
    if [ "$found" != "$cli" ] || [ -z "${LAYERFS_CALLER:-}" ]; then
        echo 'Add the following to ~/.zshrc or ~/.bashrc and run it in this shell:'
        if [ "$found" != "$cli" ]; then
            echo "export PATH=\"\$HOME/.local/bin:\$PATH\""
        fi
        if [ -z "${LAYERFS_CALLER:-}" ]; then
            echo "export LAYERFS_CALLER=\"user_\$USER\""
        fi
    fi
    if [ "$bundle" != "$arch" ]; then
        echo "This CLI needs the $arch bundle for Linux host mounts and Docker Sandboxes."
    fi
    if [ "$os" = linux ]; then
        command -v fusermount3 >/dev/null 2>&1 || echo 'Install fuse3 for non-root mounts (fusermount3 missing).'
        cat <<'EOF'
If Docker blocks Sandbox forwarding, review these nf_tables rules with your administrator:
  iptables -I DOCKER-USER -i lfs+ -j ACCEPT
  iptables -I DOCKER-USER -o lfs+ -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT
EOF
    fi
}

main() {
    repo=Ephemeral-AI-Lab/layerfs
    prefix=$HOME/.local/share/layerfs
    tag=
    bundle=auto
    remove=false
    while [ "$#" -gt 0 ]; do
        case $1 in
            --help|-h) usage; exit 0 ;;
            --no-bundle) bundle=none ;;
            --uninstall) remove=true ;;
            --version|--prefix|--repo|--bundle)
                case ${2:-} in ''|--*) die "$1 needs a value" ;; esac
                case $1 in
                    --version) tag=$2 ;;
                    --prefix) prefix=$2 ;;
                    --repo) repo=$2 ;;
                    --bundle) bundle=$2 ;;
                esac
                shift ;;
            *) die "unknown option: $1 (see --help)" ;;
        esac
        shift
    done
    case $repo in
        *[!A-Za-z0-9_./-]*|*/*/*|.*|*/.*|/*|*/) die 'expected --repo owner/repo' ;;
        */*) ;;
        *) die 'expected --repo owner/repo' ;;
    esac
    case $tag in
        .*|-*|*[!A-Za-z0-9._+-]*) die 'invalid release tag' ;;
    esac
    case $prefix in /*) ;; *) prefix=$PWD/$prefix ;; esac
    case $(uname -s) in
        Darwin) os=darwin ;;
        Linux)
            os=linux
            if grep -Eiq 'microsoft|wsl' /proc/version; then
                for dir in "$prefix" "${LAYERFS_ROOT:-$HOME/.layerfs}"; do
                    path=$(realpath -m -- "$dir")
                    case $path in
                        /mnt|/mnt/*) die "WSL2 needs a Linux filesystem outside /mnt for --prefix and LAYERFS_ROOT ($dir)" ;;
                    esac
                done
            fi ;;
        *) die 'supported systems: macOS, Linux and Windows inside WSL2' ;;
    esac
    case $(uname -m) in
        x86_64|amd64) arch=x86_64 ;;
        aarch64|arm64) arch=aarch64 ;;
        *) die 'supported CPUs: x86_64 and aarch64' ;;
    esac
    case $bundle in
        auto) bundle=$arch ;;
        x86_64|aarch64|none) ;;
        *) die '--bundle must be auto, x86_64, aarch64 or none' ;;
    esac

    releases=$prefix/releases
    current=$prefix/current
    cli=$HOME/.local/bin/layerfs
    tmp=$prefix/.layerfs-install.lock
    stage=
    active=
    if [ "$remove" = true ] && [ ! -d "$prefix" ]; then return; fi
    mkdir -p "$prefix"
    mkdir -m 700 "$tmp" || die "cannot acquire $tmp (another install running?)"
    trap cleanup EXIT
    trap 'exit 1' HUP INT TERM
    [ ! -L "$releases" ] || die "refusing symlink $releases"
    if [ -e "$current" ] || [ -L "$current" ]; then
        active=$(readlink "$current") || die "refusing to replace $current"
        case $active in
            releases/*/*) die "unmanaged $current" ;;
            releases/*) managed "$prefix/$active" || die "unmanaged $current" ;;
            *) die "unmanaged $current" ;;
        esac
    fi
    if [ "$remove" = true ]; then
        uninstall
        return
    fi
    if [ -e "$cli" ] || [ -L "$cli" ]; then
        [ "$(readlink "$cli" || :)" = "$current/bin/layerfs" ] || die "refusing to replace $cli"
    fi
    [ -n "$tag" ] || nightly
    release=$releases/$tag
    old=
    if [ -e "$release" ] || [ -L "$release" ]; then
        managed "$release" || die "refusing to replace $release"
        old=$releases/$dest
    fi
    base=https://github.com/$repo/releases/download/$tag
    host=layerfs-$tag-$os-$arch.tar.gz
    guest=layerfs-$tag-bundle-linux-$bundle.tar.gz
    download "$base/SHA256SUMS" "$tmp/SHA256SUMS"
    fetch_archive "$host"
    if [ "$bundle" != none ]; then fetch_archive "$guest"; fi

    mkdir -p "$releases" "$HOME/.local/bin"
    stage=$(mktemp -d "$releases/.layerfs.XXXXXXXX")
    tar -xzf "$tmp/$host" -C "$stage"
    [ -x "$stage/bin/layerfs-daemon" ] || die 'host archive lacks layerfs-daemon'
    if [ "$os" = linux ]; then
        [ -x "$stage/bin/layerfs-sandbox-helper" ] || die 'host archive lacks layerfs-sandbox-helper'
    fi
    if [ "$bundle" != none ]; then
        tar -xzf "$tmp/$guest" -C "$stage"
        sealed=$stage/bundle/linux-$bundle
        [ -s "$sealed/bundle.json" ] && [ -x "$sealed/layerfs-daemon" ] &&
            [ -x "$sealed/layerfs" ] && [ -x "$sealed/layerfs-sandbox-helper" ] &&
            [ -s "$sealed/sandbox-image.tar" ] || die "incomplete Linux $bundle bundle"
    fi
    "$stage/bin/layerfs" --version || die 'new CLI failed its version check'
    printf '%s\n' "$tag" > "$stage/.layerfs-install"
    replace_link "${stage##*/}" "$release"
    if [ "$active" != "releases/$tag" ]; then replace_link "releases/$tag" "$current"; fi
    if [ ! -L "$cli" ]; then ln -s "$current/bin/layerfs" "$cli"; fi
    if [ -n "$old" ]; then rm -rf "$old"; fi
    diagnostics
}

main "$@"
